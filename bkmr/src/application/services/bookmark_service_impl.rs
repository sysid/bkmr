// src/application/services/bookmark_service_impl.rs
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::application::error::{ApplicationError, ApplicationResult};
use crate::application::services::bookmark_service::{
    BackupRestoreItem, BackupRestoreState, BookmarkService, ImportReport, RestorePreview,
};
use crate::domain::blob::{blob_refs, Blob};
use crate::domain::bookmark::{Bookmark, BookmarkBuilder};
use crate::domain::embedding::Embedder;
use crate::domain::embedding_policy::EmbeddingPolicy;
use crate::domain::error::DomainError;
use crate::domain::error_context::ApplicationErrorContext;
use crate::domain::history::HistoryEntry;
use crate::domain::repositories::blob_repository::BlobRepository;
use crate::domain::repositories::import_repository::{
    BackupEntry, BookmarkImportData, FileImportData, ImportRepository,
};
use crate::domain::repositories::query::{BookmarkQuery, SortDirection};
use crate::domain::repositories::repository::BookmarkRepository;
use crate::domain::repositories::vector_repository::VectorRepository;
use crate::domain::search::{HybridSearch, HybridSearchOutcome, HybridSearchResult, RrfFusion};
use crate::domain::system_tag::SystemTag;
use crate::domain::tag::Tag;
use crate::infrastructure::http;
use crate::util::helper::calc_content_hash;
use crate::util::validation::ValidationHelper;
use std::path::Path;
use tracing::{debug, info, instrument, warn};

/// Names of the fields a backup restore brings back that differ, in a fixed order
fn changed_fields(current: &Bookmark, restored: &Bookmark) -> Vec<&'static str> {
    [
        ("url", current.url != restored.url),
        ("title", current.title != restored.title),
        ("description", current.description != restored.description),
        ("tags", current.tags != restored.tags),
        ("opener", current.opener != restored.opener),
        ("embeddable", current.embeddable != restored.embeddable),
    ]
    .into_iter()
    .filter_map(|(name, differs)| differs.then_some(name))
    .collect()
}

#[derive(Debug)]
pub struct BookmarkServiceImpl<R: BookmarkRepository + BlobRepository> {
    repository: Arc<R>,
    embedder: Arc<dyn Embedder>,
    vector_repository: Arc<dyn VectorRepository>,
    import_repository: Arc<dyn ImportRepository>,
    embedding_policy: EmbeddingPolicy,
    /// Named base paths (`$NAME/...` in a stored file path), from the loaded config
    base_paths: HashMap<String, String>,
}

impl<R: BookmarkRepository + BlobRepository> BookmarkServiceImpl<R> {
    pub fn new(
        repository: Arc<R>,
        embedder: Arc<dyn Embedder>,
        vector_repository: Arc<dyn VectorRepository>,
        import_repository: Arc<dyn ImportRepository>,
    ) -> Self {
        Self {
            repository,
            embedder,
            vector_repository,
            import_repository,
            embedding_policy: EmbeddingPolicy::default(),
            base_paths: HashMap::new(),
        }
    }

    /// Use the base paths of the loaded config, so that `--config` decides them.
    pub fn with_base_paths(mut self, base_paths: HashMap<String, String>) -> Self {
        self.base_paths = base_paths;
        self
    }

    /// Replace the built-in embedding policy with the configured one.
    pub fn with_embedding_policy(mut self, embedding_policy: EmbeddingPolicy) -> Self {
        self.embedding_policy = embedding_policy;
        self
    }

    /// Generate and store embedding for a bookmark if content produces one.
    /// Silently succeeds if the embedder returns None (e.g., DummyEmbedding).
    ///
    /// Note: bookmark persistence and embedding storage use separate database
    /// connections (Diesel vs rusqlite). If embedding fails after the bookmark
    /// was committed, the bookmark survives without an embedding. This is an
    /// accepted trade-off — `bkmr backfill` will repair missing embeddings.
    fn upsert_embedding_for_bookmark(
        &self,
        bookmark_id: i32,
        content: &str,
    ) -> ApplicationResult<()> {
        match self.embedder.embed_document(content)? {
            Some(embedding) => {
                self.vector_repository
                    .upsert_embedding(bookmark_id, &embedding)
                    .app_context("upserting embedding into vector repository")?;
                debug!("Stored embedding for bookmark {}", bookmark_id);
            }
            None => {
                debug!(
                    "Embedder returned None for bookmark {} — skipping vector upsert",
                    bookmark_id
                );
            }
        }
        Ok(())
    }
}

impl<R: BookmarkRepository + BlobRepository> BookmarkServiceImpl<R> {
    /// A deleted bookmark built again from its history entry, under its old ID. Creation time
    /// and access count start anew: history does not keep them. Never one imported from a file:
    /// `preview_restore` refuses those, so the file columns stay empty.
    fn rebuild_from_history(
        &self,
        entry: &HistoryEntry,
        tags: HashSet<Tag>,
    ) -> ApplicationResult<Bookmark> {
        let mut bookmark = Bookmark::new(&entry.url, &entry.title, &entry.description, tags)
            .app_context("creating bookmark from history entry")?;
        bookmark.set_id(entry.bookmark_id);
        bookmark.set_embeddable(self.resolve_embeddable(&bookmark.tags, Some(entry.embeddable)));
        bookmark.opener = entry.opener.clone();
        Ok(bookmark)
    }

    /// What restoring one backup entry would do. The checks mirror `preview_restore`, so a
    /// backup restore refuses what a history restore refuses.
    fn plan_backup_entry(&self, entry: &BackupEntry) -> ApplicationResult<BackupRestoreState> {
        let Some(id) = entry.id else {
            return Ok(BackupRestoreState::NoId);
        };
        let current = self
            .repository
            .get_by_id(id)
            .with_app_context(|| format!("loading bookmark {}", id))?;

        if let Some(file_path) = current
            .as_ref()
            .and_then(|b| b.file_path.clone())
            .or_else(|| entry.file_path.clone())
        {
            return Ok(BackupRestoreState::FileBacked { file_path });
        }

        let url_holder = self
            .repository
            .exists_by_url(&entry.url)
            .app_context("checking if bookmark with URL already exists")?;
        if let Some(blocking_id) = url_holder.filter(|&holder| holder != id) {
            return Ok(BackupRestoreState::Conflict { blocking_id });
        }

        match current {
            Some(current) => {
                let mut restored = current.clone();
                restored.url = entry.url.clone();
                restored.title = entry.title.clone();
                restored.description = entry.description.clone();
                restored
                    .set_tags(entry.tags.clone())
                    .with_app_context(|| format!("setting tags of backup entry #{}", id))?;
                restored.opener = entry.opener.clone();
                // An export without the field keeps the current choice
                restored.embeddable = self.resolve_embeddable(
                    &restored.tags,
                    Some(entry.embeddable.unwrap_or(current.embeddable)),
                );

                let fields = changed_fields(&current, &restored);
                if fields.is_empty() {
                    return Ok(BackupRestoreState::Unchanged);
                }
                Ok(BackupRestoreState::Changed {
                    current: Box::new(current),
                    restored: Box::new(restored),
                    fields,
                })
            }
            None => {
                let mut restored = Bookmark::new(
                    &entry.url,
                    &entry.title,
                    &entry.description,
                    entry.tags.clone(),
                )
                .with_app_context(|| format!("creating bookmark from backup entry #{}", id))?;
                restored.set_id(id);
                restored.set_embeddable(self.resolve_embeddable(&restored.tags, entry.embeddable));
                restored.opener = entry.opener.clone();
                // Unlike history, the backup has the real creation time
                if entry.created_at.is_some() {
                    restored.created_at = entry.created_at;
                }
                Ok(BackupRestoreState::Deleted {
                    restored: Box::new(restored),
                })
            }
        }
    }

    /// The images a restorable entry needs that are not stored must come intact from the backup.
    /// Returns the state with the images to store before writing, or `MissingBlobs` naming the
    /// ones that are damaged in the backup or not in it at all. An image that is still stored needs
    /// no copy in the backup, but an intact copy is stored again all the same: an earlier entry of
    /// the same restore, or another bkmr, can collect the stored one before this entry is written.
    fn plan_backup_images(
        &self,
        entry: &BackupEntry,
        state: BackupRestoreState,
    ) -> ApplicationResult<(BackupRestoreState, Vec<Blob>)> {
        if !matches!(
            state,
            BackupRestoreState::Changed { .. } | BackupRestoreState::Deleted { .. }
        ) {
            return Ok((state, Vec::new()));
        }
        let refs = blob_refs(&entry.url);
        let not_stored = self
            .repository
            .missing(&refs)
            .app_context("checking the images a backup entry references")?;

        let (mut carried, mut damaged, mut absent) = (Vec::new(), Vec::new(), Vec::new());
        for sha in refs {
            match entry.blobs.iter().find(|blob| blob.sha256 == sha) {
                Some(blob) if blob.verified_mime().is_some() => carried.push(blob.clone()),
                _ if !not_stored.contains(&sha) => {} // stored, used as it is
                Some(_) => damaged.push(sha),
                None => absent.push(sha),
            }
        }
        // A damaged image is the harder problem: report it first
        if !damaged.is_empty() {
            return Ok((
                BackupRestoreState::MissingBlobs {
                    shas: damaged,
                    damaged: true,
                },
                Vec::new(),
            ));
        }
        if !absent.is_empty() {
            return Ok((
                BackupRestoreState::MissingBlobs {
                    shas: absent,
                    damaged: false,
                },
                Vec::new(),
            ));
        }
        Ok((state, carried))
    }

    /// The images to store before a load-json writes `imports`: every intact copy the file carries
    /// for an image its entries reference, stored or not, for the same reason as in
    /// `plan_backup_images`. Fails with `MissingBlobs` naming the images that are neither stored
    /// nor carried intact.
    fn plan_import_images(&self, imports: &[BookmarkImportData]) -> ApplicationResult<Vec<Blob>> {
        let mut refs: Vec<String> = Vec::new();
        for sha in imports.iter().flat_map(|import| blob_refs(&import.url)) {
            if !refs.contains(&sha) {
                refs.push(sha);
            }
        }
        let not_stored = self
            .repository
            .missing(&refs)
            .app_context("checking the images a JSON file references")?;

        let (mut carried, mut missing) = (Vec::new(), Vec::new());
        for sha in refs {
            let intact = imports
                .iter()
                .flat_map(|import| &import.blobs)
                .find(|blob| blob.sha256 == sha && blob.verified_mime().is_some());
            match intact {
                Some(blob) => carried.push(blob.clone()),
                None if not_stored.contains(&sha) => missing.push(sha),
                None => {} // stored, used as it is
            }
        }
        if !missing.is_empty() {
            return Err(DomainError::MissingBlobs(missing).into());
        }
        Ok(carried)
    }

    /// Write a deleted bookmark again under its old ID. Embeds before writing, so that a failed
    /// embedding leaves no row behind whose vector a retry would then never create.
    fn reinsert(&self, mut bookmark: Bookmark) -> ApplicationResult<Bookmark> {
        let id = bookmark.id.ok_or_else(|| {
            ApplicationError::Validation("Bookmark ID is required to add it again".to_string())
        })?;
        let embedding = if bookmark.embeddable {
            let content = bookmark.get_content_for_embedding();
            bookmark.content_hash = Some(calc_content_hash(&content));
            self.embedder.embed_document(&content)?
        } else {
            None
        };

        self.repository
            .reinsert(&bookmark)
            .with_app_context(|| format!("adding bookmark {} again", id))?;

        if let Some(embedding) = embedding {
            self.vector_repository
                .upsert_embedding(id, &embedding)
                .app_context("upserting embedding into vector repository")?;
        }
        Ok(bookmark)
    }
}

impl<R: BookmarkRepository + BlobRepository> BookmarkService for BookmarkServiceImpl<R> {
    #[instrument(skip(self, tags), level = "debug",
               fields(url = %url, title = %title.unwrap_or("None"), fetch_metadata = %fetch_metadata))]
    fn add_bookmark(
        &self,
        url: &str,
        title: Option<&str>,
        description: Option<&str>,
        tags: Option<&HashSet<Tag>>,
        fetch_metadata: bool,
        embed: Option<bool>,
        opener: Option<&str>,
    ) -> ApplicationResult<Bookmark> {
        // Check if bookmark with URL already exists
        let existing_id = self
            .repository
            .exists_by_url(url)
            .app_context("checking if bookmark with URL already exists")?;
        if let Some(existing_id) = existing_id {
            return Err(ApplicationError::BookmarkExists(
                existing_id,
                url.to_string(),
            ));
        }

        let (title_str, desc_str, _keywords) =
            if fetch_metadata && (url.starts_with("http://") || url.starts_with("https://")) {
                // Try to fetch metadata from web URLs
                match http::load_url_details(url) {
                    Ok((t, d, k)) => (
                        title.map_or(t, |user_title| user_title.to_string()),
                        description.map_or(d, |user_desc| user_desc.to_string()),
                        k,
                    ),
                    Err(e) => {
                        debug!("Failed to fetch URL metadata: {}", e);
                        (
                            title.map_or_else(|| "Untitled".to_string(), |t| t.to_string()),
                            description.map_or_else(String::new, ToString::to_string),
                            String::new(),
                        )
                    }
                }
            } else {
                // Use provided or default values for non-web URLs or when fetching is disabled
                (
                    title.map_or_else(|| "Untitled".to_string(), ToString::to_string),
                    description.map_or_else(String::new, ToString::to_string),
                    String::new(),
                )
            };

        let all_tags = tags.cloned().unwrap_or_default();

        // Create and save bookmark
        debug!(
            "Creating bookmark: '{}' with {} tags",
            title_str,
            all_tags.len()
        );
        let mut bookmark = Bookmark::new(url, &title_str, &desc_str, all_tags)
            .app_context("creating new bookmark from provided data")?;
        bookmark.set_embeddable(self.resolve_embeddable(&bookmark.tags, embed));
        bookmark.opener = opener.and_then(|s| {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        });

        // Same hash as update_bookmark, so that an unchanged bookmark is not embedded again
        if bookmark.embeddable {
            bookmark.content_hash = Some(calc_content_hash(&bookmark.get_content_for_embedding()));
        }

        self.repository
            .add(&mut bookmark)
            .app_context("saving new bookmark to repository")?;

        // Generate and store embedding if bookmark is embeddable and has an ID
        if bookmark.embeddable {
            if let Some(id) = bookmark.id {
                let content = bookmark.get_content_for_embedding();
                self.upsert_embedding_for_bookmark(id, &content)?;
            }
        }

        info!(bookmark_id = ?bookmark.id, title = %bookmark.title, "Bookmark created");
        Ok(bookmark)
    }

    fn resolve_embeddable(&self, tags: &HashSet<Tag>, requested: Option<bool>) -> bool {
        let embeddable = self.embedding_policy.resolve(tags, requested);
        if requested == Some(false) && embeddable {
            warn!(
                "Embedding forced on: the embedding policy sets this bookmark type to \"always\""
            );
        }
        embeddable
    }

    #[instrument(skip(self), level = "debug")]
    fn delete_bookmark(&self, id: i32) -> ApplicationResult<bool> {
        ValidationHelper::validate_bookmark_id(id)
            .app_context("validating bookmark ID for deletion")?;

        let result = self
            .repository
            .delete(id)
            .with_app_context(|| format!("deleting bookmark with ID {}", id))?;

        // Best-effort: remove embedding from vector store (may not exist)
        if let Err(e) = self.vector_repository.delete_embedding(id) {
            debug!(
                "Could not delete embedding for bookmark {}: {} (may not exist)",
                id, e
            );
        }

        if result {
            info!(bookmark_id = id, "Bookmark deleted");
        }
        Ok(result)
    }

    #[instrument(skip(self), level = "debug")]
    fn purge_bookmark(&self, id: i32) -> ApplicationResult<bool> {
        ValidationHelper::validate_bookmark_id(id)
            .app_context("validating bookmark ID for purge")?;

        // In this order, each step strict: the scrub must find nothing left to remove. Every step can
        // run again, so that a retry finishes after any failure.
        self.vector_repository
            .delete_embedding(id)
            .with_app_context(|| format!("deleting embedding of bookmark {}", id))?;
        let removed = self
            .repository
            .purge(id)
            .with_app_context(|| format!("purging bookmark with ID {}", id))?;
        self.repository
            .scrub()
            .app_context("removing traces of deleted text from the database files")?;

        Ok(removed)
    }

    #[instrument(skip(self), level = "debug")]
    fn get_history(
        &self,
        bookmark_id: Option<i32>,
        tag: Option<&Tag>,
        limit: i64,
    ) -> ApplicationResult<Vec<HistoryEntry>> {
        if let Some(id) = bookmark_id {
            ValidationHelper::validate_bookmark_id(id)
                .app_context("validating bookmark ID for history")?;
        }
        self.repository
            .get_history(bookmark_id, tag, limit)
            .app_context("loading history")
    }

    #[instrument(skip(self), level = "debug")]
    fn count_history(&self, bookmark_id: i32) -> ApplicationResult<usize> {
        self.repository
            .count_history(bookmark_id)
            .app_context("counting history entries")
    }

    #[instrument(skip(self), level = "debug")]
    fn restore_bookmark(&self, history_id: i32) -> ApplicationResult<Bookmark> {
        let preview = self.preview_restore(history_id)?;
        match preview.current {
            Some(_) => self.update_bookmark(preview.restored, false),
            None => self.reinsert(preview.restored),
        }
    }

    #[instrument(skip(self), level = "debug")]
    fn preview_restore(&self, history_id: i32) -> ApplicationResult<RestorePreview> {
        let entry = self
            .repository
            .get_history_entry(history_id)
            .with_app_context(|| format!("loading history entry {}", history_id))?
            .ok_or_else(|| {
                ApplicationError::Other(format!("History entry {} not found", history_id))
            })?;

        let current = self
            .repository
            .get_by_id(entry.bookmark_id)
            .with_app_context(|| format!("loading bookmark {}", entry.bookmark_id))?;
        // Imported bookmarks keep history so that a diff shows what each import changed, but the
        // file decides their content. Writing back to it is not ours to do, and with the file left
        // newer, the next edit or import would silently undo the restore. A deleted one added
        // again would point at a file that may be gone, and the next import-files
        // --delete-missing would delete it again. The bookmark as it is now decides, so one
        // detached from its file can be restored.
        match &current {
            Some(bookmark) => {
                if let Some(path) = &bookmark.file_path {
                    return Err(ApplicationError::Other(format!(
                        "Bookmark {id} is imported from {path}, which decides its content: change \
                         that file instead. History keeps its old states to compare \
                         (bkmr history -p {id}), but a restore would be undone by the next edit \
                         or import",
                        id = entry.bookmark_id,
                    )));
                }
            }
            None => {
                if let Some(path) = &entry.file_path {
                    return Err(ApplicationError::Other(format!(
                        "Bookmark {id} was imported from {path}: to bring it back, restore that \
                         file and run bkmr import-files. History keeps its last state to compare \
                         (bkmr history -p {id}), but added again here it would point at a file \
                         that may be gone",
                        id = entry.bookmark_id,
                    )));
                }
            }
        }

        // Checked here rather than left to the database, so a preview fails like the restore
        let existing_id = self
            .repository
            .exists_by_url(&entry.url)
            .app_context("checking if bookmark with URL already exists")?;
        if let Some(existing_id) = existing_id.filter(|&holder| holder != entry.bookmark_id) {
            return Err(ApplicationError::BookmarkExists(
                existing_id,
                entry.url.clone(),
            ));
        }

        let tags = Tag::parse_tags(&entry.tags).app_context("parsing tags of history entry")?;
        let restored = match &current {
            Some(bookmark) => {
                let mut restored = bookmark.clone();
                restored.url = entry.url.clone();
                restored.title = entry.title.clone();
                restored.description = entry.description.clone();
                restored.opener = entry.opener.clone();
                restored
                    .set_tags(tags)
                    .app_context("setting tags of history entry")?;
                restored
            }
            None => self.rebuild_from_history(&entry, tags)?,
        };

        Ok(RestorePreview {
            entry,
            current,
            restored,
        })
    }

    #[instrument(skip(self), level = "debug")]
    fn get_bookmark(&self, id: i32) -> ApplicationResult<Option<Bookmark>> {
        ValidationHelper::validate_bookmark_id(id)
            .app_context("validating bookmark ID for retrieval")?;

        let bookmark = self
            .repository
            .get_by_id(id)
            .with_app_context(|| format!("retrieving bookmark with ID {}", id))?;
        Ok(bookmark)
    }

    #[instrument(skip(self), level = "debug")]
    fn set_bookmark_embeddable(&self, id: i32, embeddable: bool) -> ApplicationResult<Bookmark> {
        let mut bookmark = ValidationHelper::validate_and_get_bookmark(id, &*self.repository)
            .with_app_context(|| {
                format!(
                    "validating and retrieving bookmark with ID {} for embeddable setting",
                    id
                )
            })?;

        bookmark.set_embeddable(embeddable);

        // Turning embedding on forces creation; turning it off is handled by update_bookmark
        self.update_bookmark(bookmark, embeddable)
    }

    // Note: This embedding logic could be moved to a dedicated domain service
    // to better separate concerns between bookmark persistence and embedding computation
    #[instrument(skip(self), level = "debug")]
    fn update_bookmark(
        &self,
        mut bookmark: Bookmark,
        force_embedding: bool,
    ) -> ApplicationResult<Bookmark> {
        ValidationHelper::validate_bookmark_id(bookmark.id.ok_or_else(|| {
            ApplicationError::Validation("Bookmark ID is required for update".to_string())
        })?)
        .app_context("validating bookmark ID for update operation")?;

        // Every write goes through here, tag changes included, so "always" cannot be escaped
        bookmark.embeddable = self.resolve_embeddable(&bookmark.tags, Some(bookmark.embeddable));

        let content = bookmark.get_content_for_embedding();
        let new_hash = calc_content_hash(&content);

        // Only update embedding if embeddable flag is true
        let mut embedding = None;
        if bookmark.embeddable {
            // Generate new embedding if forced or content has changed
            if force_embedding || bookmark.content_hash.as_ref() != Some(&new_hash) {
                debug!(
                    "Generating new embedding (force={}, content_changed={})",
                    force_embedding,
                    bookmark.content_hash.as_ref() != Some(&new_hash)
                );

                embedding = self.embedder.embed_document(&content)?;
                bookmark.content_hash = Some(new_hash);
                bookmark.embedding = None;
            } else {
                debug!("Skipping embedding generation - content unchanged and not forced");
            }
        } else {
            // Clear embedding if not embeddable. The vector store must follow the flag, or
            // the bookmark stays findable through semantic search.
            bookmark.embedding = None;
            bookmark.content_hash = None;
            if let Some(id) = bookmark.id {
                self.vector_repository
                    .delete_embedding(id)
                    .with_app_context(|| format!("deleting embedding of bookmark {}", id))?;
            }
        }

        // The row before a new vector: the database can still refuse the write, for example a URL
        // that is taken, and the vector store must not end up describing text the row does not have.
        self.repository
            .update(&bookmark)
            .with_app_context(|| match bookmark.id {
                Some(id) => format!("updating bookmark with ID {id}"),
                None => "updating bookmark without ID".to_string(),
            })?;

        if let (Some(id), Some(embedding)) = (bookmark.id, embedding) {
            self.vector_repository
                .upsert_embedding(id, &embedding)
                .app_context("upserting embedding into vector repository")?;
            debug!("Stored embedding for bookmark {}", id);
        }
        info!(bookmark_id = ?bookmark.id, "Bookmark updated");
        Ok(bookmark)
    }

    #[instrument(skip(self, tags), level = "debug")]
    fn replace_bookmark_tags(&self, id: i32, tags: &HashSet<Tag>) -> ApplicationResult<Bookmark> {
        let mut bookmark = ValidationHelper::validate_and_get_bookmark(id, &*self.repository)?;

        bookmark.set_tags(tags.clone())?;
        self.update_bookmark(bookmark, false)
    }

    #[instrument(skip_all, level = "debug")]
    fn search_bookmarks(&self, query: &BookmarkQuery) -> ApplicationResult<Vec<Bookmark>> {
        debug!("Searching bookmarks with query: {:?}", query);

        let bookmarks = self.repository.search(query)?;
        debug!(result_count = bookmarks.len(), "Search complete");
        Ok(bookmarks)
    }

    #[instrument(skip(self, search), level = "debug", fields(query = %search.query, mode = ?search.mode))]
    fn hybrid_search(&self, search: &HybridSearch) -> ApplicationResult<HybridSearchOutcome> {
        use crate::domain::search::{cosine_from_l2, RankedResult, SearchMode};

        if search.query.trim().is_empty() {
            return Err(ApplicationError::Validation(
                "hybrid search query must not be empty (use `search` to browse by tags)"
                    .to_string(),
            ));
        }

        let limit = search.effective_limit();
        let internal_limit = std::cmp::max(limit * 4, 20);
        let k = 60.0;

        // Step 0: Tag pre-filtering — get allowed ID set if tags are specified
        let filter_ids = if search.has_tag_filters() {
            let all_bookmarks = self.repository.get_all()?;
            let filtered = search.apply_tag_filters(&all_bookmarks);
            let ids: std::collections::HashSet<i32> =
                filtered.into_iter().filter_map(|b| b.id).collect();
            if ids.is_empty() {
                return Ok(HybridSearchOutcome {
                    hits: vec![],
                    missing_embeddings: false,
                });
            }
            Some(ids)
        } else {
            None
        };

        // Step 1: FTS ranked search, `None` in semantic mode: then no hit can claim a
        // keyword match either way
        let mut fts_ranked: Option<Vec<RankedResult>> = if search.mode == SearchMode::Semantic {
            None
        } else {
            Some(
                self.repository
                    .get_bookmarks_fts_ranked(&search.fts_query(), filter_ids.as_ref())?,
            )
        };
        // Taken before the cut below: a keyword hit ranked past it can still enter through
        // semantic search, and must not then be reported as a meaning-only match
        let fts_ids: Option<HashSet<i32>> = fts_ranked
            .as_ref()
            .map(|ranked| ranked.iter().map(|r| r.bookmark_id).collect());
        if let Some(ranked) = fts_ranked.as_mut() {
            ranked.truncate(internal_limit);
        }

        // Step 2: Semantic search (skip if exact mode or no embeddings), as (id, L2 distance)
        let missing_embeddings = search.mode != SearchMode::Exact
            && self.embedder.dimensions() > 0
            && !self.vector_repository.has_embeddings()?;
        let nearest: Vec<(i32, f64)> = if search.mode == SearchMode::Exact
            || self.embedder.dimensions() == 0
            || missing_embeddings
        {
            vec![]
        } else {
            // sqlite-vec rejects the query too, but its message does not say how to fix it
            let model_dims = self.embedder.dimensions();
            if let Some(stored_dims) = self.vector_repository.get_dimensions()? {
                if stored_dims != model_dims {
                    return Err(ApplicationError::Other(format!(
                        "Embedding dimension mismatch: model={}, stored={}. Run `bkmr backfill --force` to regenerate.",
                        model_dims, stored_dims
                    )));
                }
            }
            match self.embedder.embed_query(&search.query)? {
                Some(embedding) => self.vector_repository.search_nearest_filtered(
                    &embedding,
                    internal_limit,
                    filter_ids.as_ref(),
                )?,
                None => vec![],
            }
        };
        let sem_ranked: Vec<RankedResult> = nearest
            .iter()
            .enumerate()
            .map(|(rank, (id, _distance))| RankedResult {
                bookmark_id: *id,
                rank,
            })
            .collect();
        let similarities: HashMap<i32, f64> = nearest
            .iter()
            .map(|(id, distance)| (*id, cosine_from_l2(*distance)))
            .collect();

        // Step 3: RRF fusion
        let fused = RrfFusion::fuse(
            fts_ranked.as_deref().unwrap_or_default(),
            &sem_ranked,
            k,
            limit,
        );

        // Step 4: Hydrate bookmarks
        let mut results = Vec::with_capacity(fused.len());
        for (bookmark_id, rrf_score) in fused {
            if let Some(bookmark) = self.repository.get_by_id(bookmark_id)? {
                results.push(HybridSearchResult::new(
                    bookmark,
                    rrf_score,
                    similarities.get(&bookmark_id).copied(),
                    fts_ids.as_ref().map(|ids| ids.contains(&bookmark_id)),
                ));
            }
        }

        debug!(result_count = results.len(), "Hybrid search complete");
        Ok(HybridSearchOutcome {
            hits: results,
            missing_embeddings,
        })
    }

    #[instrument(skip(self), level = "debug")]
    fn get_all_bookmarks(
        &self,
        sort_direction: Option<SortDirection>,
        limit: Option<usize>,
    ) -> ApplicationResult<Vec<Bookmark>> {
        let bookmarks = match sort_direction {
            Some(direction) => self.repository.get_by_access_date(direction, limit)?,
            None => {
                let mut query = BookmarkQuery::new();
                if let Some(limit_val) = limit {
                    query = query.with_limit(Some(limit_val));
                }
                self.repository.search(&query)?
            }
        };

        Ok(bookmarks)
    }

    #[instrument(skip(self), level = "debug")]
    fn get_random_uris(&self, count: usize) -> ApplicationResult<Vec<Bookmark>> {
        let bookmarks = self.repository.get_random_uris(count)?;
        Ok(bookmarks)
    }

    #[instrument(skip(self), level = "debug")]
    fn get_bookmarks_for_forced_backfill(&self) -> ApplicationResult<Vec<Bookmark>> {
        let all_bookmarks = self.repository.get_all()?;
        let filtered_bookmarks = all_bookmarks
            .into_iter()
            .filter(|bookmark| bookmark.embeddable)
            .collect();
        Ok(filtered_bookmarks)
    }

    #[instrument(skip(self), level = "debug")]
    fn get_bookmarks_without_embeddings(&self) -> ApplicationResult<Vec<Bookmark>> {
        let embedded_ids = self.vector_repository.get_embedded_ids()?;
        // Use SQL-level filter for embeddable bookmarks, then exclude already-embedded
        let bookmarks = self.repository.get_embeddable_without_embeddings()?;
        Ok(bookmarks
            .into_iter()
            .filter(|b| b.id.map_or(true, |id| !embedded_ids.contains(&id)))
            .collect())
    }

    #[instrument(skip(self), level = "debug")]
    fn embed_bookmark(&self, id: i32) -> ApplicationResult<bool> {
        let bookmark = self
            .get_bookmark(id)?
            .ok_or(ApplicationError::BookmarkNotFound(id))?;
        if !bookmark.embeddable {
            return Ok(false);
        }
        let content = bookmark.get_content_for_embedding();
        let Some(embedding) = self.embedder.embed_document(&content)? else {
            return Ok(false);
        };

        let hash = calc_content_hash(&content);
        if bookmark.content_hash.as_ref() != Some(&hash) {
            let mut hashed = bookmark;
            hashed.content_hash = Some(hash);
            self.repository
                .update(&hashed)
                .with_app_context(|| format!("storing content hash of bookmark {}", id))?;
        }
        self.vector_repository
            .upsert_embedding(id, &embedding)
            .app_context("upserting embedding into vector repository")?;
        Ok(true)
    }

    #[instrument(skip(self), level = "debug")]
    fn get_embedded_ids(&self) -> ApplicationResult<HashSet<i32>> {
        Ok(self.vector_repository.get_embedded_ids()?)
    }

    #[instrument(skip(self), level = "debug")]
    fn prune_embeddings(&self, dry_run: bool) -> ApplicationResult<Vec<i32>> {
        // Compare against embeddable rows rather than select non-embeddable ones, so that
        // vectors whose bookmark no longer exists are removed too.
        let embeddable_ids: HashSet<i32> = self
            .get_bookmarks_for_forced_backfill()?
            .into_iter()
            .filter_map(|bookmark| bookmark.id)
            .collect();
        let mut stale_ids: Vec<i32> = self
            .vector_repository
            .get_embedded_ids()?
            .difference(&embeddable_ids)
            .copied()
            .collect();
        stale_ids.sort_unstable();

        if !dry_run {
            for id in &stale_ids {
                self.vector_repository
                    .delete_embedding(*id)
                    .with_app_context(|| format!("deleting embedding of bookmark {}", id))?;
            }
        }
        Ok(stale_ids)
    }

    #[instrument(skip(self), level = "debug")]
    fn verify_bookmark(&self, id: i32) -> ApplicationResult<()> {
        ValidationHelper::validate_bookmark_id(id)
            .app_context("validating bookmark ID for verification")?;

        self.repository.mark_verified(id)?;
        Ok(())
    }

    #[instrument(skip(self), level = "debug")]
    fn record_bookmark_access(&self, id: i32) -> ApplicationResult<Bookmark> {
        self.repository.record_access(id)?;

        ValidationHelper::validate_and_get_bookmark(id, &*self.repository)
    }

    /// Bulk-create bookmarks from JSON array. Creates full Bookmark objects (url, title,
    /// description, tags) and generates embeddings via `Bookmark::get_content_for_embedding()`
    /// (type-aware dispatch). Skips URLs that already exist — no update support.
    #[instrument(skip(self), level = "debug")]
    fn load_json_bookmarks(
        &self,
        path: &str,
        dry_run: bool,
        embed: Option<bool>,
    ) -> ApplicationResult<usize> {
        let imports = self
            .import_repository
            .import_json_bookmarks(path)
            .map_err(|e| ApplicationError::Other(format!("Failed to import data: {}", e)))?;

        // An image this database does not store and the file does not carry intact fails the
        // load before anything is written, and fails a dry run the same way (FR-006). The check
        // inside each write stays the safety net against a collection running in between.
        let carried = self.plan_import_images(&imports)?;
        if dry_run {
            return Ok(imports.len());
        }
        // No size limit, as in a restore: a lowered limit must not make an old export unloadable
        for blob in &carried {
            let mime = blob
                .verified_mime()
                .expect("plan_import_images keeps verified ones");
            self.repository
                .put(&blob.data, mime)
                .with_app_context(|| format!("storing image {}", blob.sha256))?;
        }

        let mut processed_count = 0;

        for import in imports {
            // Check if bookmark with URL already exists
            if let Some(existing_id) = self.repository.exists_by_url(&import.url)? {
                debug!(
                    "Bookmark with URL {} already exists (ID: {}), skipping",
                    import.url, existing_id
                );
                continue;
            }

            debug!("Processing import: {}", import.url);

            // Create the bookmark
            let mut bookmark =
                Bookmark::new(&import.url, &import.title, &import.content, import.tags)?;
            bookmark.set_embeddable(self.resolve_embeddable(&bookmark.tags, embed));

            // Same hash as update_bookmark, so that an unchanged bookmark is not embedded again
            if bookmark.embeddable {
                bookmark.content_hash =
                    Some(calc_content_hash(&bookmark.get_content_for_embedding()));
            }

            self.repository.add(&mut bookmark)?;

            // Generate embedding after bookmark has an ID
            if bookmark.embeddable {
                if let Some(id) = bookmark.id {
                    let content = bookmark.get_content_for_embedding();
                    self.upsert_embedding_for_bookmark(id, &content)?;
                }
            }

            processed_count += 1;
        }

        info!(count = processed_count, path = %path, "JSON import complete");
        Ok(processed_count)
    }

    #[instrument(skip(self), level = "debug")]
    fn plan_backup_restore(&self, path: &str) -> ApplicationResult<Vec<BackupRestoreItem>> {
        let entries = self
            .import_repository
            .read_backup(path)
            .with_app_context(|| format!("reading backup {}", path))?;

        let mut seen = HashSet::new();
        for id in entries.iter().filter_map(|entry| entry.id) {
            if !seen.insert(id) {
                return Err(ApplicationError::Validation(format!(
                    "Backup {} lists bookmark ID {} more than once",
                    path, id
                )));
            }
        }

        entries
            .into_iter()
            .map(|entry| {
                let state = self.plan_backup_entry(&entry)?;
                let (state, blobs) = self.plan_backup_images(&entry, state)?;
                Ok(BackupRestoreItem {
                    id: entry.id,
                    title: entry.title,
                    state,
                    blobs,
                })
            })
            .collect()
    }

    #[instrument(skip(self), level = "debug")]
    fn apply_backup_restore(&self, item: &BackupRestoreItem) -> ApplicationResult<Bookmark> {
        if !item.is_restorable() {
            return Err(ApplicationError::Validation(format!(
                "Backup entry {} is not restorable: {:?}",
                item.id
                    .map_or_else(|| format!("'{}'", item.title), |id| format!("#{}", id)),
                item.state
            )));
        }
        // Images first: the bookmark write rejects content whose images are not stored (FR-006).
        // Checked again, the item may not come from `plan_backup_restore`. No size limit: a
        // lowered limit must not make an old backup unrestorable.
        for blob in &item.blobs {
            let mime = blob.verified_mime().ok_or_else(|| {
                ApplicationError::Validation(format!(
                    "Image {} in the backup does not match its bytes",
                    blob.sha256
                ))
            })?;
            self.repository
                .put(&blob.data, mime)
                .with_app_context(|| format!("restoring image {}", blob.sha256))?;
        }
        match &item.state {
            BackupRestoreState::Changed { restored, .. } => {
                self.update_bookmark((**restored).clone(), false)
            }
            BackupRestoreState::Deleted { restored } => self.reinsert((**restored).clone()),
            _ => unreachable!("checked by is_restorable above"),
        }
    }

    /// Import files from directories with frontmatter parsing. Stores full content in url,
    /// tracks source file (file_path, file_mtime, file_hash) for smart editing. Generates
    /// embeddings via `Bookmark::get_content_for_embedding()` (type-aware dispatch).
    /// Supports incremental updates (--update) and orphan cleanup (--delete-missing).
    #[instrument(skip(self), level = "debug")]
    fn import_files(
        &self,
        paths: &[String],
        update: bool,
        delete_missing: bool,
        dry_run: bool,
        verbose: bool,
        base_path_name: Option<&str>,
        embed: Option<bool>,
    ) -> ApplicationResult<ImportReport> {
        use crate::domain::repositories::import_repository::ImportOptions;

        debug!("Starting file import: paths={:?}, update={}, delete_missing={}, dry_run={}, verbose={}, base_path={:?}", 
               paths, update, delete_missing, dry_run, verbose, base_path_name);

        // Resolve actual scan paths based on base path
        let actual_scan_paths = if let Some(base_name) = base_path_name {
            if let Some(base_value) = self.base_paths.get(base_name) {
                let expanded_base = crate::config::resolve_file_path(&self.base_paths, base_value);
                // Convert relative paths to absolute paths under the base
                paths
                    .iter()
                    .map(|relative_path| {
                        let full_path = std::path::Path::new(&expanded_base).join(relative_path);
                        full_path.to_string_lossy().to_string()
                    })
                    .collect()
            } else {
                return Err(ApplicationError::Other(format!(
                    "Base path '{}' not found in configuration",
                    base_name
                )));
            }
        } else {
            // No base path - use paths as provided
            paths.to_vec()
        };

        let options = ImportOptions {
            update,
            delete_missing,
            dry_run,
            verbose,
        };

        // Get file data from repository using resolved paths
        let file_imports = self
            .import_repository
            .import_files(&actual_scan_paths, &options)
            .map_err(|e| ApplicationError::Other(format!("Failed to scan files: {}", e)))?;

        debug!("Found {} files to process", file_imports.len());

        let mut report = ImportReport::default();

        // Process each file import
        // An unknown type, or an image this database does not store (FR-006), fails the import
        // before anything is written, and fails a dry run the same way. The check inside each
        // write stays the safety net against a collection running in between.
        let mut referenced: Vec<String> = Vec::new();
        for file_data in &file_imports {
            Self::file_type(file_data)?;
            for sha in blob_refs(&file_data.content) {
                if !referenced.contains(&sha) {
                    referenced.push(sha);
                }
            }
        }
        let missing = self.repository.missing(&referenced)?;
        if !missing.is_empty() {
            return Err(DomainError::MissingBlobs(missing).into());
        }

        for file_data in &file_imports {
            // Check for duplicate names
            if let Some(existing) = self.find_bookmark_by_name(&file_data.name)? {
                if !update {
                    // Exit with code 65 - duplicate name without --update flag
                    return Err(ApplicationError::DuplicateName {
                        name: file_data.name.clone(),
                        existing_id: existing.id.unwrap_or(-1),
                        file_path: file_data.file_path.display().to_string(),
                    });
                }

                // Check if content or metadata has changed
                let content_changed = existing.file_hash.as_ref() != Some(&file_data.file_hash);
                let metadata_changed = self.has_metadata_changed(&existing, file_data)?;

                if !content_changed && !metadata_changed {
                    debug!("Skipping {}: no changes detected", file_data.name);
                    continue;
                }

                // Update existing bookmark
                if !dry_run {
                    self.update_bookmark_from_file(&existing, file_data, base_path_name)?;
                }
                let changed = match (content_changed, metadata_changed) {
                    (true, true) => "content and metadata",
                    (true, false) => "content",
                    _ => "metadata",
                };
                report.updated.push((file_data.name.clone(), changed));
            } else {
                // Create new bookmark
                if !dry_run {
                    self.create_bookmark_from_file(file_data, base_path_name, embed)?;
                }
                report.added.push(file_data.name.clone());
            }
        }

        // Handle delete missing functionality
        if delete_missing {
            let orphaned = self.find_orphaned_bookmarks(&actual_scan_paths, &file_imports)?;
            for bookmark in orphaned {
                let Some(id) = bookmark.id else { continue };
                if !dry_run {
                    self.delete_bookmark(id)?;
                }
                report.deleted.push((bookmark.title, id));
            }
        }

        let (added, updated, deleted) = report.counts();
        info!(added, updated, deleted, "File import complete");
        Ok(report)
    }

    #[instrument(skip(self), level = "debug")]
    fn sync_from_file(&self, id: i32) -> ApplicationResult<Bookmark> {
        let bookmark = self
            .get_bookmark(id)?
            .ok_or(ApplicationError::BookmarkNotFound(id))?;
        let stored_path = bookmark.file_path.clone().ok_or_else(|| {
            ApplicationError::Validation(format!("Bookmark {} is not imported from a file", id))
        })?;
        let resolved = crate::config::resolve_file_path(&self.base_paths, &stored_path);
        let file_data = self
            .import_repository
            .read_file(Path::new(&resolved))
            .with_app_context(|| format!("reading source file of bookmark {}", id))?;

        let mut updated = bookmark;
        Self::apply_file_data(&mut updated, &file_data, stored_path)?;
        self.update_bookmark(updated, false)
    }
}

impl<R: BookmarkRepository + BlobRepository> BookmarkServiceImpl<R> {
    /// Find bookmark by name (for duplicate detection)
    fn find_bookmark_by_name(&self, name: &str) -> ApplicationResult<Option<Bookmark>> {
        // Search for bookmarks with matching title (name is stored as title)
        let mut query = BookmarkQuery::new();
        // Quote the search term to handle special characters like hyphens
        query.text_query = Some(format!("\"{}\"", name));

        let results = self.repository.search(&query)?;

        // Find exact title match (case-sensitive)
        for bookmark in results {
            if bookmark.title == name {
                return Ok(Some(bookmark));
            }
        }

        Ok(None)
    }

    /// The type a file declares in its frontmatter. An unknown one is an error: a typo such as
    /// `snippet` for `_snip_` must not store the file as some other type.
    fn file_type(file_data: &FileImportData) -> ApplicationResult<SystemTag> {
        SystemTag::from_tag_value(&file_data.content_type).ok_or_else(|| {
            ApplicationError::Validation(format!(
                "Unknown type '{}' in {}: use one of _snip_, _shell_, _md_, _env_, _imported_, _mem_",
                file_data.content_type,
                file_data.file_path.display()
            ))
        })
    }

    /// The file path to store: `$NAME/relative` under a named base path, else absolute.
    fn stored_file_path(
        &self,
        file: &Path,
        base_path_name: Option<&str>,
    ) -> ApplicationResult<String> {
        let Some(base_name) = base_path_name else {
            return Ok(file.display().to_string());
        };
        let base_value = self.base_paths.get(base_name).ok_or_else(|| {
            ApplicationError::Other(format!(
                "Base path '{}' not found in configuration",
                base_name
            ))
        })?;
        let expanded = crate::config::resolve_file_path(&self.base_paths, base_value);
        // The scanner canonicalizes file paths, so the base must be canonical too: a base
        // that goes through a symlink (/var on macOS) is otherwise never a prefix.
        let base = Path::new(&expanded)
            .canonicalize()
            .unwrap_or_else(|_| Path::new(&expanded).to_path_buf());
        let relative = file.strip_prefix(&base).map_err(|_| {
            ApplicationError::Other(format!(
                "File {} is not under base path {} ({})",
                file.display(),
                base_name,
                base.display()
            ))
        })?;
        Ok(crate::config::create_file_path_with_base(
            base_name,
            &relative.to_string_lossy(),
        ))
    }

    /// Put what a source file says into a bookmark: content, name, tags and type. The file
    /// decides all of them; of the bookmark's own tags only unknown `_x_` ones are kept.
    fn apply_file_data(
        bookmark: &mut Bookmark,
        file_data: &FileImportData,
        file_path: String,
    ) -> ApplicationResult<()> {
        let file_type = Self::file_type(file_data)?;
        let mut tags: HashSet<Tag> = bookmark
            .tags
            .iter()
            .filter(|tag| tag.is_system_tag() && !tag.is_known_system_tag())
            .cloned()
            .collect();
        tags.extend(file_data.tags.iter().cloned());
        tags.insert(file_type.to_tag()?);
        bookmark
            .set_tags(tags)
            .with_app_context(|| format!("setting tags from {}", file_data.file_path.display()))?;
        bookmark.url = file_data.content.clone();
        bookmark.title = file_data.name.clone();
        bookmark.file_path = Some(file_path);
        bookmark.file_mtime = Some(file_data.file_mtime as i32);
        bookmark.file_hash = Some(file_data.file_hash.clone());
        Ok(())
    }

    /// Create a new bookmark from file import data. Stores file content in url field,
    /// sets file_path/file_mtime/file_hash for source tracking, and generates embeddings
    /// via `Bookmark::get_content_for_embedding()`.
    fn create_bookmark_from_file(
        &self,
        file_data: &FileImportData,
        base_path_name: Option<&str>,
        embed: Option<bool>,
    ) -> ApplicationResult<Bookmark> {
        let file_path = self.stored_file_path(&file_data.file_path, base_path_name)?;
        let mut bookmark = BookmarkBuilder::default()
            .id(None)
            .url(file_data.content.clone())
            .title(file_data.name.clone())
            .description(String::new())
            .tags(HashSet::new())
            .access_count(0)
            .created_at(Some(chrono::Utc::now()))
            .updated_at(chrono::Utc::now())
            .embedding(None)
            .content_hash(None)
            .embeddable(false)
            .file_path(None)
            .file_mtime(None)
            .file_hash(None)
            .build()
            .map_err(|e| ApplicationError::Other(format!("Failed to build bookmark: {}", e)))?;
        Self::apply_file_data(&mut bookmark, file_data, file_path)?;
        bookmark.embeddable = self.resolve_embeddable(&bookmark.tags, embed);

        // Same hash as update_bookmark; only embeddable bookmarks carry one
        let embedding_content = bookmark.get_content_for_embedding();
        bookmark.content_hash = bookmark
            .embeddable
            .then(|| calc_content_hash(&embedding_content));

        self.repository.add(&mut bookmark)?;

        // Generate and store embedding after bookmark has an ID
        if bookmark.embeddable {
            if let Some(id) = bookmark.id {
                self.upsert_embedding_for_bookmark(id, &embedding_content)?;
            }
        }

        Ok(bookmark)
    }

    /// Update an existing bookmark from changed file data, through `update_bookmark`, which
    /// embeds again only when the embedded text changed.
    fn update_bookmark_from_file(
        &self,
        existing: &Bookmark,
        file_data: &FileImportData,
        base_path_name: Option<&str>,
    ) -> ApplicationResult<Bookmark> {
        let mut updated = existing.clone();
        let file_path = self.stored_file_path(&file_data.file_path, base_path_name)?;
        Self::apply_file_data(&mut updated, file_data, file_path)?;
        self.update_bookmark(updated, false)
    }

    /// Find orphaned bookmarks (file_path set but file no longer exists or not found in current scan)
    fn find_orphaned_bookmarks(
        &self,
        import_paths: &[String],
        current_imports: &[FileImportData],
    ) -> ApplicationResult<Vec<Bookmark>> {
        let all_bookmarks = self.repository.get_all()?;
        let mut orphaned = Vec::new();

        // Create a set of currently imported file paths for quick lookup
        let current_file_paths: HashSet<_> = current_imports
            .iter()
            .map(|import| {
                import
                    .file_path
                    .canonicalize()
                    .unwrap_or_else(|_| import.file_path.clone())
            })
            .collect();

        for bookmark in all_bookmarks {
            if let Some(file_path_str) = &bookmark.file_path {
                // Handle base path variables and resolve to absolute path
                let resolved_path =
                    crate::config::resolve_file_path(&self.base_paths, file_path_str);
                let path = Path::new(&resolved_path);

                // Check if file still exists at the stored path
                let file_exists = path.exists();

                // Check if this file was found in the current import scan
                let canonical_path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
                let found_in_scan = current_file_paths.contains(&canonical_path);

                // If the file doesn't exist OR it wasn't found in the current scan, it's orphaned
                if !file_exists || !found_in_scan {
                    // Verify the file was under one of the import paths
                    let should_delete = import_paths.iter().any(|import_path| {
                        path.starts_with(import_path)
                            || path
                                .canonicalize()
                                .unwrap_or_else(|_| path.to_path_buf())
                                .starts_with(
                                    Path::new(import_path)
                                        .canonicalize()
                                        .unwrap_or_else(|_| Path::new(import_path).to_path_buf()),
                                )
                    });

                    if should_delete {
                        orphaned.push(bookmark);
                    }
                }
            }
        }

        Ok(orphaned)
    }

    /// Check if metadata (tags, name, type) has changed
    fn has_metadata_changed(
        &self,
        existing: &Bookmark,
        file_data: &FileImportData,
    ) -> ApplicationResult<bool> {
        // Check if title changed
        if existing.title != file_data.name {
            return Ok(true);
        }

        // Check if tags changed (ignore system tags for comparison)
        let existing_user_tags: HashSet<_> = existing
            .tags
            .iter()
            .filter(|tag| !tag.value().starts_with('_') || !tag.value().ends_with('_'))
            .cloned()
            .collect();
        let file_user_tags: HashSet<_> = file_data
            .tags
            .iter()
            .filter(|tag| !tag.value().starts_with('_') || !tag.value().ends_with('_'))
            .cloned()
            .collect();

        if existing_user_tags != file_user_tags {
            return Ok(true);
        }

        // Check if the type the file declares changed
        Ok(!existing.is_system_tag(Self::file_type(file_data)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::embedding_policy::EmbeddingMode;
    use crate::domain::error::{DomainError, DomainResult};
    use crate::domain::history_retention::HistoryRetention;
    use crate::domain::system_tag::SystemTag;
    use crate::infrastructure::embeddings::dummy_provider::DummyEmbedding;
    use crate::infrastructure::repositories::json_import_repository::JsonImportRepository;
    use crate::infrastructure::repositories::sqlite::repository::SqliteBookmarkRepository;
    use crate::util::testing::{init_test_env, setup_test_db, EnvGuard};
    use std::collections::{HashMap, HashSet};
    use std::sync::Mutex;

    /// Embedder returning a fixed vector, so that tests can see whether embedding happened.
    #[derive(Debug)]
    struct StubEmbedder;

    impl Embedder for StubEmbedder {
        fn embed_document(&self, _text: &str) -> DomainResult<Option<Vec<f32>>> {
            Ok(Some(vec![0.1; 4]))
        }

        fn embed_query(&self, _text: &str) -> DomainResult<Option<Vec<f32>>> {
            Ok(Some(vec![0.1; 4]))
        }

        fn dimensions(&self) -> usize {
            4
        }
    }

    /// Embedder that always fails, standing in for a missing model or a provider outage.
    #[derive(Debug)]
    struct FailingEmbedder;

    impl Embedder for FailingEmbedder {
        fn embed_document(&self, _text: &str) -> DomainResult<Option<Vec<f32>>> {
            Err(DomainError::BookmarkOperationFailed(
                "embedding failed".to_string(),
            ))
        }

        fn embed_query(&self, _text: &str) -> DomainResult<Option<Vec<f32>>> {
            Ok(None)
        }

        fn dimensions(&self) -> usize {
            4
        }
    }

    /// In-memory vector store recording which bookmarks currently have a vector.
    #[derive(Debug, Default)]
    struct RecordingVectorRepository {
        ids: Mutex<HashSet<i32>>,
        upserts: std::sync::atomic::AtomicUsize,
        fail_delete: std::sync::atomic::AtomicBool,
    }

    impl RecordingVectorRepository {
        fn has_vector(&self, id: i32) -> bool {
            self.ids.lock().expect("lock not poisoned").contains(&id)
        }
    }

    impl VectorRepository for RecordingVectorRepository {
        fn init_vec_table(&self, _dimensions: usize) -> DomainResult<()> {
            Ok(())
        }

        fn upsert_embedding(&self, bookmark_id: i32, _embedding: &[f32]) -> DomainResult<()> {
            self.upserts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.ids
                .lock()
                .expect("lock not poisoned")
                .insert(bookmark_id);
            Ok(())
        }

        fn delete_embedding(&self, bookmark_id: i32) -> DomainResult<()> {
            if self.fail_delete.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(DomainError::BookmarkOperationFailed(
                    "vector store unavailable".to_string(),
                ));
            }
            self.ids
                .lock()
                .expect("lock not poisoned")
                .remove(&bookmark_id);
            Ok(())
        }

        fn search_nearest(
            &self,
            _query_embedding: &[f32],
            _limit: usize,
        ) -> DomainResult<Vec<(i32, f64)>> {
            Ok(vec![])
        }

        fn has_embeddings(&self) -> DomainResult<bool> {
            Ok(!self.ids.lock().expect("lock not poisoned").is_empty())
        }

        fn get_dimensions(&self) -> DomainResult<Option<usize>> {
            Ok(Some(4))
        }

        fn clear_all(&self) -> DomainResult<()> {
            self.ids.lock().expect("lock not poisoned").clear();
            Ok(())
        }

        fn get_embedded_ids(&self) -> DomainResult<HashSet<i32>> {
            Ok(self.ids.lock().expect("lock not poisoned").clone())
        }

        fn search_nearest_filtered(
            &self,
            _query_embedding: &[f32],
            _limit: usize,
            _filter_ids: Option<&HashSet<i32>>,
        ) -> DomainResult<Vec<(i32, f64)>> {
            Ok(vec![])
        }
    }

    fn create_service_with_recorded_vectors() -> (
        BookmarkServiceImpl<SqliteBookmarkRepository>,
        Arc<RecordingVectorRepository>,
    ) {
        create_service_with_policy(EmbeddingPolicy::default())
    }

    fn create_service_with_policy(
        policy: EmbeddingPolicy,
    ) -> (
        BookmarkServiceImpl<SqliteBookmarkRepository>,
        Arc<RecordingVectorRepository>,
    ) {
        let vectors = Arc::new(RecordingVectorRepository::default());
        let service = BookmarkServiceImpl::new(
            Arc::new(setup_test_db()),
            Arc::new(StubEmbedder),
            vectors.clone(),
            Arc::new(JsonImportRepository::new()),
        )
        .with_embedding_policy(policy);
        (service, vectors)
    }

    fn policy_with_snippets_off() -> EmbeddingPolicy {
        EmbeddingPolicy {
            snippet: EmbeddingMode::Off,
            ..EmbeddingPolicy::default()
        }
    }

    fn tag_set(values: &[&str]) -> HashSet<Tag> {
        values.iter().map(|v| Tag::new(v).unwrap()).collect()
    }

    fn add_memory(service: &BookmarkServiceImpl<SqliteBookmarkRepository>, url: &str) -> Bookmark {
        service
            .add_bookmark(
                url,
                Some("Memory"),
                None,
                Some(&tag_set(&["_mem_", "fact"])),
                false,
                None,
                None,
            )
            .unwrap()
    }

    fn add_snippet(
        service: &BookmarkServiceImpl<SqliteBookmarkRepository>,
        content: &str,
        title: &str,
    ) -> Bookmark {
        service
            .add_bookmark(
                content,
                Some(title),
                None,
                Some(&tag_set(&["_snip_", "demo"])),
                false,
                None,
                None,
            )
            .unwrap()
    }

    /// Writes `bookmarks` the way `bkmr search --json` does, so plans read a real export
    fn write_backup(bookmarks: &[Bookmark]) -> tempfile::NamedTempFile {
        let views =
            crate::infrastructure::json::JsonBookmarkView::from_domain_collection(bookmarks, None);
        let mut file = tempfile::NamedTempFile::new().unwrap();
        serde_json::to_writer(&mut file, &views).unwrap();
        file
    }

    fn plan_item(items: &[BackupRestoreItem], id: i32) -> &BackupRestoreItem {
        items
            .iter()
            .find(|item| item.id == Some(id))
            .unwrap_or_else(|| panic!("plan has no entry for #{}", id))
    }

    #[test]
    fn given_snippet_edited_after_backup_when_planning_then_it_is_changed_in_url_and_title_and_nothing_is_written(
    ) {
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _vectors) = create_service_with_recorded_vectors();
        let snippet = add_snippet(&service, "echo v1", "Greeting");
        let id = snippet.id.unwrap();
        let backup = write_backup(&[snippet.clone()]);
        let mut edited = snippet;
        edited.url = "echo v2".to_string();
        edited.title = "Greeting v2".to_string();
        service.update_bookmark(edited, false).unwrap();

        let plan = service
            .plan_backup_restore(backup.path().to_str().unwrap())
            .unwrap();

        match &plan_item(&plan, id).state {
            BackupRestoreState::Changed {
                current,
                restored,
                fields,
            } => {
                assert_eq!(current.url, "echo v2");
                assert_eq!(restored.url, "echo v1");
                assert_eq!(restored.title, "Greeting");
                assert_eq!(fields, &vec!["url", "title"]);
            }
            other => panic!("expected Changed, got {:?}", other),
        }
        assert_eq!(service.get_bookmark(id).unwrap().unwrap().url, "echo v2");
    }

    #[test]
    fn given_changed_bookmark_when_applying_restore_then_backup_state_returns_under_the_same_id() {
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _vectors) = create_service_with_recorded_vectors();
        let mut snippet = add_snippet(&service, "echo v1", "Greeting");
        snippet.opener = Some("vim {}".to_string());
        let snippet = service.update_bookmark(snippet, false).unwrap();
        let id = snippet.id.unwrap();
        let backup = write_backup(&[snippet.clone()]);
        let mut edited = snippet;
        edited.url = "echo v2".to_string();
        edited.description = "edited".to_string();
        edited.opener = None;
        edited.set_tags(tag_set(&["_snip_", "other"])).unwrap();
        service.update_bookmark(edited, false).unwrap();
        let plan = service
            .plan_backup_restore(backup.path().to_str().unwrap())
            .unwrap();

        service.apply_backup_restore(plan_item(&plan, id)).unwrap();

        let restored = service.get_bookmark(id).unwrap().unwrap();
        assert_eq!(restored.url, "echo v1");
        assert_eq!(restored.description, "");
        assert_eq!(restored.tags, tag_set(&["_snip_", "demo"]));
        assert_eq!(restored.opener.as_deref(), Some("vim {}"));
    }

    #[test]
    fn given_deleted_bookmark_when_restoring_from_backup_then_it_returns_under_its_old_id_with_its_creation_time(
    ) {
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _vectors) = create_service_with_recorded_vectors();
        let mut snippet = add_snippet(&service, "echo gone", "Gone");
        let id = snippet.id.unwrap();
        let created = chrono::DateTime::parse_from_rfc3339("2025-03-04T05:06:07+00:00")
            .unwrap()
            .with_timezone(&chrono::Utc);
        snippet.created_at = Some(created);
        let backup = write_backup(&[snippet]);
        service.delete_bookmark(id).unwrap();
        let plan = service
            .plan_backup_restore(backup.path().to_str().unwrap())
            .unwrap();
        assert!(matches!(
            plan_item(&plan, id).state,
            BackupRestoreState::Deleted { .. }
        ));

        service.apply_backup_restore(plan_item(&plan, id)).unwrap();

        let restored = service.get_bookmark(id).unwrap().unwrap();
        assert_eq!(restored.url, "echo gone");
        assert_eq!(restored.tags, tag_set(&["_snip_", "demo"]));
        assert_eq!(restored.created_at, Some(created));
    }

    /// Writes `bookmarks` the way `bkmr search --json --blobs` does: each entry carries the
    /// blobs among `blobs` that its content references
    fn write_backup_carrying(
        bookmarks: &[Bookmark],
        blobs: &[crate::domain::blob::Blob],
    ) -> tempfile::NamedTempFile {
        use crate::infrastructure::json::{JsonBlob, JsonBookmarkView};
        let mut views = JsonBookmarkView::from_domain_collection(bookmarks, None);
        for (view, bookmark) in views.iter_mut().zip(bookmarks) {
            let refs = crate::domain::blob::blob_refs(&bookmark.url);
            view.blobs = Some(
                blobs
                    .iter()
                    .filter(|blob| refs.contains(&blob.sha256))
                    .map(JsonBlob::from)
                    .collect(),
            );
        }
        let mut file = tempfile::NamedTempFile::new().unwrap();
        serde_json::to_writer(&mut file, &views).unwrap();
        file
    }

    fn add_image_note(
        service: &BookmarkServiceImpl<SqliteBookmarkRepository>,
        image: &[u8],
        title: &str,
    ) -> (Bookmark, crate::domain::blob::Blob) {
        let sha = service.repository.put(image, "image/png").unwrap();
        let note = service
            .add_bookmark(
                &format!("{title}\n\n![shot](bkmr-blob:{sha})"),
                Some(title),
                None,
                Some(&tag_set(&["_md_"])),
                false,
                Some(false),
                None,
            )
            .unwrap();
        let blob = crate::domain::blob::Blob {
            sha256: sha,
            mime: "image/png".to_string(),
            data: image.to_vec(),
        };
        (note, blob)
    }

    #[test]
    fn given_backup_carrying_the_image_of_a_purged_note_when_restoring_then_note_and_image_come_back(
    ) {
        // Arrange: purge takes the image along (FR-010)
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _vectors) = create_service_with_recorded_vectors();
        let image = b"\x89PNG\r\n\x1a\n restore round trip".to_vec();
        let (note, blob) = add_image_note(&service, &image, "Round Trip Note");
        let id = note.id.unwrap();
        let backup =
            write_backup_carrying(std::slice::from_ref(&note), std::slice::from_ref(&blob));
        service.purge_bookmark(id).unwrap();
        assert!(service.repository.get(&blob.sha256).unwrap().is_none());

        // Act
        let plan = service
            .plan_backup_restore(backup.path().to_str().unwrap())
            .unwrap();
        service.apply_backup_restore(plan_item(&plan, id)).unwrap();

        // Assert
        assert_eq!(service.get_bookmark(id).unwrap().unwrap().url, note.url);
        let stored = service.repository.get(&blob.sha256).unwrap().unwrap();
        assert_eq!(stored.data, image);
    }

    #[test]
    fn given_carried_image_collected_between_planning_and_applying_when_restoring_then_the_backup_copy_is_stored(
    ) {
        // Arrange: the deleted note's saved state keeps the image stored while the plan is made
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _vectors) = create_service_with_recorded_vectors();
        let image = b"\x89PNG\r\n\x1a\n collected after planning".to_vec();
        let (note, blob) = add_image_note(&service, &image, "Late Collected Note");
        let id = note.id.unwrap();
        let backup =
            write_backup_carrying(std::slice::from_ref(&note), std::slice::from_ref(&blob));
        service.delete_bookmark(id).unwrap();
        let plan = service
            .plan_backup_restore(backup.path().to_str().unwrap())
            .unwrap();
        // An earlier entry of the same restore, or another bkmr, removes the last reference
        service.purge_bookmark(id).unwrap();
        assert!(service.repository.get(&blob.sha256).unwrap().is_none());

        // Act
        service.apply_backup_restore(plan_item(&plan, id)).unwrap();

        // Assert
        assert_eq!(service.get_bookmark(id).unwrap().unwrap().url, note.url);
        let stored = service.repository.get(&blob.sha256).unwrap().unwrap();
        assert_eq!(stored.data, image);
    }

    #[test]
    fn given_backup_with_altered_image_bytes_when_planning_then_that_entry_is_missing_damaged_images_and_the_other_restores(
    ) {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _vectors) = create_service_with_recorded_vectors();
        let (note, blob) = add_image_note(
            &service,
            b"\x89PNG\r\n\x1a\n original bytes",
            "Damaged Note",
        );
        let plain = add_snippet(&service, "echo plain", "Plain");
        let altered = crate::domain::blob::Blob {
            data: b"\x89PNG\r\n\x1a\n altered bytes".to_vec(),
            ..blob.clone()
        };
        let backup = write_backup_carrying(&[note.clone(), plain.clone()], &[altered]);
        service.purge_bookmark(note.id.unwrap()).unwrap();
        service.delete_bookmark(plain.id.unwrap()).unwrap();

        // Act
        let plan = service
            .plan_backup_restore(backup.path().to_str().unwrap())
            .unwrap();

        // Assert: the damaged entry names the sha and stays out; the other one restores
        let damaged = plan_item(&plan, note.id.unwrap());
        assert!(
            matches!(&damaged.state, BackupRestoreState::MissingBlobs { shas, damaged: true } if shas == &vec![blob.sha256.clone()]),
            "{:?}",
            damaged.state
        );
        assert!(!damaged.is_restorable());
        service
            .apply_backup_restore(plan_item(&plan, plain.id.unwrap()))
            .unwrap();
        assert!(service.get_bookmark(plain.id.unwrap()).unwrap().is_some());
        assert!(
            service.repository.get(&blob.sha256).unwrap().is_none(),
            "altered bytes never stored"
        );
    }

    #[test]
    fn given_backup_without_images_for_a_purged_note_when_planning_then_it_is_missing_images_not_damaged(
    ) {
        // Arrange: a backup made with plain --json
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _vectors) = create_service_with_recorded_vectors();
        let (note, blob) = add_image_note(
            &service,
            b"\x89PNG\r\n\x1a\n backup without blobs",
            "Lost Image Note",
        );
        let backup = write_backup(std::slice::from_ref(&note));
        service.purge_bookmark(note.id.unwrap()).unwrap();

        // Act
        let plan = service
            .plan_backup_restore(backup.path().to_str().unwrap())
            .unwrap();

        // Assert
        let item = plan_item(&plan, note.id.unwrap());
        assert!(
            matches!(&item.state, BackupRestoreState::MissingBlobs { shas, damaged: false } if shas == &vec![blob.sha256.clone()]),
            "{:?}",
            item.state
        );
    }

    #[test]
    fn given_image_removed_by_an_edit_but_kept_by_history_when_planning_then_backup_needs_not_carry_it(
    ) {
        // Arrange: the saved state of the edit keeps the image stored (FR-008)
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _vectors) = create_service_with_recorded_vectors();
        let (note, _blob) = add_image_note(
            &service,
            b"\x89PNG\r\n\x1a\n kept by history",
            "Edited Note",
        );
        let backup = write_backup(std::slice::from_ref(&note));
        let mut edited = note.clone();
        edited.url = "image dropped".to_string();
        service.update_bookmark(edited, false).unwrap();

        // Act
        let plan = service
            .plan_backup_restore(backup.path().to_str().unwrap())
            .unwrap();

        // Assert
        let item = plan_item(&plan, note.id.unwrap());
        assert!(
            matches!(item.state, BackupRestoreState::Changed { .. }),
            "{:?}",
            item.state
        );
        service.apply_backup_restore(item).unwrap();
        assert_eq!(
            service.get_bookmark(note.id.unwrap()).unwrap().unwrap().url,
            note.url
        );
    }

    #[test]
    fn given_bookmark_unchanged_since_backup_when_planning_then_it_is_unchanged_and_not_restorable()
    {
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _vectors) = create_service_with_recorded_vectors();
        let snippet = add_snippet(&service, "echo same", "Same");
        let id = snippet.id.unwrap();
        let backup = write_backup(&[snippet]);

        let plan = service
            .plan_backup_restore(backup.path().to_str().unwrap())
            .unwrap();

        let item = plan_item(&plan, id);
        assert!(matches!(item.state, BackupRestoreState::Unchanged));
        assert!(!item.is_restorable());
    }

    #[test]
    fn given_bookmark_added_after_backup_when_planning_then_the_plan_does_not_mention_it() {
        // Restore never deletes: what the backup does not know stays as it is
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _vectors) = create_service_with_recorded_vectors();
        let old = add_snippet(&service, "echo old", "Old");
        let backup = write_backup(&[old]);
        let newer = add_snippet(&service, "echo newer", "Newer");

        let plan = service
            .plan_backup_restore(backup.path().to_str().unwrap())
            .unwrap();

        assert!(plan.iter().all(|item| item.id != newer.id));
        assert_eq!(plan.len(), 1);
    }

    #[test]
    fn given_deleted_bookmark_whose_url_another_bookmark_now_has_when_planning_then_it_is_a_conflict_naming_that_bookmark(
    ) {
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _vectors) = create_service_with_recorded_vectors();
        let snippet = add_snippet(&service, "echo taken", "Original");
        let id = snippet.id.unwrap();
        let backup = write_backup(&[snippet]);
        service.delete_bookmark(id).unwrap();
        let other = add_snippet(&service, "echo taken", "Successor");

        let plan = service
            .plan_backup_restore(backup.path().to_str().unwrap())
            .unwrap();

        match plan_item(&plan, id).state {
            BackupRestoreState::Conflict { blocking_id } => {
                assert_eq!(Some(blocking_id), other.id)
            }
            ref other => panic!("expected Conflict, got {:?}", other),
        }
    }

    #[test]
    fn given_changed_bookmark_whose_old_url_another_bookmark_now_has_when_planning_then_it_is_a_conflict(
    ) {
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _vectors) = create_service_with_recorded_vectors();
        let snippet = add_snippet(&service, "echo a", "A");
        let id = snippet.id.unwrap();
        let backup = write_backup(&[snippet.clone()]);
        let mut edited = snippet;
        edited.url = "echo b".to_string();
        service.update_bookmark(edited, false).unwrap();
        let other = add_snippet(&service, "echo a", "Holder");

        let plan = service
            .plan_backup_restore(backup.path().to_str().unwrap())
            .unwrap();

        match plan_item(&plan, id).state {
            BackupRestoreState::Conflict { blocking_id } => {
                assert_eq!(Some(blocking_id), other.id)
            }
            ref other => panic!("expected Conflict, got {:?}", other),
        }
    }

    #[test]
    fn given_bookmark_imported_from_a_file_when_planning_then_it_is_file_backed_and_not_restorable()
    {
        // Same rule as history restore: the file decides the content
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _vectors) = create_service_with_recorded_vectors();
        let mut snippet = add_snippet(&service, "echo file v1", "From file");
        snippet.file_path = Some("/tmp/script.sh".to_string());
        let snippet = service.update_bookmark(snippet, false).unwrap();
        let id = snippet.id.unwrap();
        let backup = write_backup(&[snippet.clone()]);
        let mut edited = snippet;
        edited.url = "echo file v2".to_string();
        service.update_bookmark(edited, false).unwrap();

        let plan = service
            .plan_backup_restore(backup.path().to_str().unwrap())
            .unwrap();

        let item = plan_item(&plan, id);
        match &item.state {
            BackupRestoreState::FileBacked { file_path } => {
                assert_eq!(file_path, "/tmp/script.sh")
            }
            other => panic!("expected FileBacked, got {:?}", other),
        }
        assert!(!item.is_restorable());
    }

    #[test]
    fn given_entry_without_id_when_planning_then_it_is_listed_as_without_id() {
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _vectors) = create_service_with_recorded_vectors();
        let mut file = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(
            &mut file,
            br#"[{"url": "https://example.com/x", "title": "Hand", "description": "", "tags": []}]"#,
        )
        .unwrap();

        let plan = service
            .plan_backup_restore(file.path().to_str().unwrap())
            .unwrap();

        assert_eq!(plan.len(), 1);
        assert!(matches!(plan[0].state, BackupRestoreState::NoId));
        assert_eq!(plan[0].title, "Hand");
    }

    #[test]
    fn given_backup_listing_an_id_twice_when_planning_then_it_fails() {
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _vectors) = create_service_with_recorded_vectors();
        let snippet = add_snippet(&service, "echo twice", "Twice");
        let backup = write_backup(&[snippet.clone(), snippet]);

        let result = service.plan_backup_restore(backup.path().to_str().unwrap());

        assert!(result.is_err());
    }

    #[test]
    fn given_unchanged_entry_when_applying_restore_then_it_fails() {
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _vectors) = create_service_with_recorded_vectors();
        let snippet = add_snippet(&service, "echo same", "Same");
        let id = snippet.id.unwrap();
        let backup = write_backup(&[snippet]);
        let plan = service
            .plan_backup_restore(backup.path().to_str().unwrap())
            .unwrap();

        assert!(service.apply_backup_restore(plan_item(&plan, id)).is_err());
    }

    #[test]
    fn given_memory_corrected_after_backup_when_restored_from_backup_then_history_keeps_the_correction(
    ) {
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _vectors) = create_service_with_recorded_vectors();
        let memory = add_memory(&service, "old fact");
        let id = memory.id.unwrap();
        let backup = write_backup(&[memory.clone()]);
        let mut corrected = memory;
        corrected.url = "corrected fact".to_string();
        service.update_bookmark(corrected, false).unwrap();
        let plan = service
            .plan_backup_restore(backup.path().to_str().unwrap())
            .unwrap();

        service.apply_backup_restore(plan_item(&plan, id)).unwrap();

        assert_eq!(service.get_bookmark(id).unwrap().unwrap().url, "old fact");
        assert_eq!(
            service.get_history(Some(id), None, 1).unwrap()[0].url,
            "corrected fact"
        );
    }

    #[test]
    fn given_default_policy_when_memory_is_purged_then_its_vector_and_history_are_gone() {
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, vectors) = create_service_with_recorded_vectors();
        let mut memory = add_memory(&service, "purge me");
        let id = memory.id.unwrap();
        assert!(vectors.has_vector(id), "default policy embeds memories");
        memory.url = "purge me too".to_string();
        service.update_bookmark(memory, false).unwrap();

        assert!(service.purge_bookmark(id).unwrap());

        assert!(service.get_bookmark(id).unwrap().is_none());
        assert!(service.get_history(Some(id), None, 10).unwrap().is_empty());
        assert!(!vectors.has_vector(id));
    }

    #[test]
    fn given_failing_vector_store_when_purging_then_fails_and_keeps_the_row_for_a_retry() {
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, vectors) = create_service_with_recorded_vectors();
        let memory = add_memory(&service, "purge retry");
        let id = memory.id.unwrap();
        vectors
            .fail_delete
            .store(true, std::sync::atomic::Ordering::SeqCst);

        assert!(service.purge_bookmark(id).is_err());
        assert!(service.get_bookmark(id).unwrap().is_some());

        vectors
            .fail_delete
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(service.purge_bookmark(id).unwrap());
        assert!(!vectors.has_vector(id));
    }

    #[test]
    fn given_unknown_id_when_purging_then_reports_nothing_removed() {
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _vectors) = create_service_with_recorded_vectors();

        assert!(!service.purge_bookmark(99999).unwrap());
    }

    #[test]
    fn given_updated_memory_when_previewing_restore_then_saved_and_current_state_are_returned_and_nothing_is_written(
    ) {
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _vectors) = create_service_with_recorded_vectors();
        let mut memory = add_memory(&service, "old text");
        let id = memory.id.unwrap();
        memory.url = "new text".to_string();
        service.update_bookmark(memory, false).unwrap();
        let history_id = service.get_history(Some(id), None, 10).unwrap()[0].history_id;

        let preview = service.preview_restore(history_id).unwrap();

        assert_eq!(preview.entry.history_id, history_id);
        assert_eq!(preview.current.unwrap().url, "new text");
        assert_eq!(preview.restored.id, Some(id));
        assert_eq!(preview.restored.url, "old text");
        assert_eq!(preview.restored.tags, tag_set(&["_mem_", "fact"]));
        assert_eq!(service.get_bookmark(id).unwrap().unwrap().url, "new text");
        assert_eq!(service.get_history(Some(id), None, 10).unwrap().len(), 1);
    }

    #[test]
    fn given_deleted_memory_when_previewing_restore_then_there_is_no_current_bookmark_and_it_stays_deleted(
    ) {
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _vectors) = create_service_with_recorded_vectors();
        let id = add_memory(&service, "deleted text").id.unwrap();
        service.delete_bookmark(id).unwrap();
        let history_id = service.get_history(Some(id), None, 1).unwrap()[0].history_id;

        let preview = service.preview_restore(history_id).unwrap();

        assert!(preview.current.is_none());
        assert_eq!(preview.restored.id, Some(id));
        assert_eq!(preview.restored.url, "deleted text");
        assert_eq!(preview.restored.tags, tag_set(&["_mem_", "fact"]));
        assert!(service.get_bookmark(id).unwrap().is_none());
    }

    #[test]
    fn given_deleted_memory_whose_content_another_bookmark_now_has_when_previewing_restore_then_it_fails(
    ) {
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _vectors) = create_service_with_recorded_vectors();
        let id = add_memory(&service, "shared text").id.unwrap();
        service.delete_bookmark(id).unwrap();
        let other_id = add_memory(&service, "shared text").id.unwrap();
        let history_id = service.get_history(Some(id), None, 1).unwrap()[0].history_id;

        let error = service.preview_restore(history_id).unwrap_err();

        assert!(
            matches!(&error, ApplicationError::BookmarkExists(existing, _) if *existing == other_id),
            "{error}"
        );
    }

    #[test]
    fn given_updated_memory_whose_old_content_another_bookmark_now_has_when_previewing_restore_then_it_fails(
    ) {
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _vectors) = create_service_with_recorded_vectors();
        let mut memory = add_memory(&service, "text a");
        let id = memory.id.unwrap();
        memory.url = "text b".to_string();
        service.update_bookmark(memory, false).unwrap();
        let other_id = add_memory(&service, "text a").id.unwrap();
        let history_id = service.get_history(Some(id), None, 1).unwrap()[0].history_id;

        let error = service.preview_restore(history_id).unwrap_err();

        assert!(
            matches!(&error, ApplicationError::BookmarkExists(existing, _) if *existing == other_id),
            "{error}"
        );
    }

    #[test]
    fn given_bookmark_imported_from_a_file_when_restoring_its_old_state_then_it_fails_and_says_why_and_what_to_do(
    ) {
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _vectors) = create_service_with_recorded_vectors();
        let mut snippet = add_snippet(&service, "echo file v1", "From file");
        let id = snippet.id.unwrap();
        snippet.file_path = Some("/scripts/hello.sh".to_string());
        let mut snippet = service.update_bookmark(snippet, false).unwrap();
        snippet.url = "echo file v2".to_string();
        service.update_bookmark(snippet, false).unwrap();
        let history_id = service.get_history(Some(id), None, 1).unwrap()[0].history_id;

        let error = service
            .restore_bookmark(history_id)
            .unwrap_err()
            .to_string();

        assert!(error.contains("/scripts/hello.sh"), "{error}");
        assert!(error.contains(&format!("bkmr history -p {id}")), "{error}");
        assert!(error.contains("change that file"), "{error}");
        assert_eq!(
            service.get_bookmark(id).unwrap().unwrap().url,
            "echo file v2"
        );
    }

    #[test]
    fn given_deleted_bookmark_imported_from_a_file_when_restoring_then_it_fails_and_stays_deleted()
    {
        // Added again, it would point at a file that may be gone, and the next
        // import-files --delete-missing would delete it again
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _vectors) = create_service_with_recorded_vectors();
        let mut snippet = add_snippet(&service, "echo gone", "Gone");
        let id = snippet.id.unwrap();
        snippet.file_path = Some("/scripts/gone.sh".to_string());
        service.update_bookmark(snippet, false).unwrap();
        service.delete_bookmark(id).unwrap();
        let history_id = service.get_history(Some(id), None, 1).unwrap()[0].history_id;

        let preview_error = service.preview_restore(history_id).unwrap_err().to_string();
        let restore_error = service
            .restore_bookmark(history_id)
            .unwrap_err()
            .to_string();

        assert_eq!(preview_error, restore_error);
        assert!(
            restore_error.contains("/scripts/gone.sh"),
            "{restore_error}"
        );
        assert!(
            restore_error.contains(&format!("bkmr history -p {id}")),
            "{restore_error}"
        );
        assert!(restore_error.contains("import-files"), "{restore_error}");
        assert!(service.get_bookmark(id).unwrap().is_none());
    }

    #[test]
    fn given_bookmark_no_longer_imported_when_restoring_a_state_from_its_file_then_the_text_comes_back_and_it_stays_detached(
    ) {
        // The bookmark as it is now decides: detached from its file, it is the user's to restore
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _vectors) = create_service_with_recorded_vectors();
        let mut snippet = add_snippet(&service, "echo detached", "Detached");
        let id = snippet.id.unwrap();
        snippet.file_path = Some("/scripts/detached.sh".to_string());
        let mut snippet = service.update_bookmark(snippet, false).unwrap();
        snippet.file_path = None;
        service.update_bookmark(snippet, false).unwrap();
        let history_id = service.get_history(Some(id), None, 1).unwrap()[0].history_id;

        let restored = service.restore_bookmark(history_id).unwrap();

        assert_eq!(restored.url, "echo detached");
        assert_eq!(restored.file_path, None);
    }

    #[test]
    fn given_unknown_history_id_when_previewing_restore_then_it_fails_like_restore() {
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _vectors) = create_service_with_recorded_vectors();

        let error = service.preview_restore(99999).unwrap_err();

        assert!(
            error.to_string().contains("History entry 99999 not found"),
            "{error}"
        );
    }

    #[test]
    fn given_default_policy_when_deleted_memory_is_restored_then_same_id_tags_and_a_vector() {
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, vectors) = create_service_with_recorded_vectors();
        let memory = add_memory(&service, "restore me");
        let id = memory.id.unwrap();
        service.delete_bookmark(id).unwrap();
        assert!(!vectors.has_vector(id));
        let history_id = service.get_history(Some(id), None, 1).unwrap()[0].history_id;

        let restored = service.restore_bookmark(history_id).unwrap();

        assert_eq!(restored.id, Some(id));
        assert!(restored.tags.contains(&Tag::new("_mem_").unwrap()));
        assert!(restored.tags.contains(&Tag::new("fact").unwrap()));
        assert!(vectors.has_vector(id));
    }

    #[test]
    fn given_memory_at_its_history_limit_when_oldest_state_restored_then_history_stays_at_limit() {
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let repository = setup_test_db().with_history_retention(HistoryRetention {
            memory: 2,
            ..HistoryRetention::default()
        });
        let service = BookmarkServiceImpl::new(
            Arc::new(repository),
            Arc::new(StubEmbedder),
            Arc::new(RecordingVectorRepository::default()),
            Arc::new(JsonImportRepository::new()),
        )
        .with_embedding_policy(EmbeddingPolicy::default());
        let mut memory = add_memory(&service, "port 5430");
        let id = memory.id.unwrap();
        for port in ["port 5431", "port 5432"] {
            memory.url = port.to_string();
            memory = service.update_bookmark(memory, false).unwrap();
        }
        let oldest = service.get_history(Some(id), None, 10).unwrap()[1].clone();
        assert_eq!(oldest.url, "port 5430");

        let restored = service.restore_bookmark(oldest.history_id).unwrap();

        // The restore saved "port 5432" and pushed the restored entry out: the two newest remain
        assert_eq!(restored.url, "port 5430");
        let urls: Vec<String> = service
            .get_history(Some(id), None, 10)
            .unwrap()
            .into_iter()
            .map(|entry| entry.url)
            .collect();
        assert_eq!(urls, ["port 5432", "port 5431"]);
    }

    #[test]
    fn given_failing_embedder_when_restoring_deleted_memory_then_nothing_is_written() {
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let repository = Arc::new(setup_test_db());
        let vectors = Arc::new(RecordingVectorRepository::default());
        let working = BookmarkServiceImpl::new(
            repository.clone(),
            Arc::new(StubEmbedder),
            vectors.clone(),
            Arc::new(JsonImportRepository::new()),
        )
        .with_embedding_policy(EmbeddingPolicy::default());
        let failing = BookmarkServiceImpl::new(
            repository,
            Arc::new(FailingEmbedder),
            vectors,
            Arc::new(JsonImportRepository::new()),
        )
        .with_embedding_policy(EmbeddingPolicy::default());
        let memory = add_memory(&working, "restore fails");
        let id = memory.id.unwrap();
        working.delete_bookmark(id).unwrap();
        let history_id = working.get_history(Some(id), None, 1).unwrap()[0].history_id;

        assert!(failing.restore_bookmark(history_id).is_err());

        assert!(working.get_bookmark(id).unwrap().is_none());
    }

    #[test]
    fn given_url_taken_by_another_bookmark_when_restoring_then_vector_store_is_untouched() {
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, vectors) = create_service_with_recorded_vectors();
        let mut memory = add_memory(&service, "text a");
        let id = memory.id.unwrap();
        memory.url = "text b".to_string();
        service.update_bookmark(memory, false).unwrap();
        add_memory(&service, "text a");
        let history_id = service.get_history(Some(id), None, 1).unwrap()[0].history_id;
        let upserts_before = vectors.upserts.load(std::sync::atomic::Ordering::SeqCst);

        assert!(service.restore_bookmark(history_id).is_err());

        assert_eq!(
            vectors.upserts.load(std::sync::atomic::Ordering::SeqCst),
            upserts_before
        );
        assert_eq!(service.get_bookmark(id).unwrap().unwrap().url, "text b");
    }

    #[test]
    fn given_invalid_id_when_getting_history_then_fails() {
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _vectors) = create_service_with_recorded_vectors();

        assert!(service.get_history(Some(0), None, 10).is_err());
    }

    #[test]
    fn given_type_set_to_off_when_adding_without_request_then_not_embedded() {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, vectors) = create_service_with_policy(policy_with_snippets_off());
        let tags = tag_set(&["_snip_"]);

        // Act
        let bookmark = service
            .add_bookmark(
                "echo off",
                Some("Off"),
                None,
                Some(&tags),
                false,
                None,
                None,
            )
            .unwrap();

        // Assert
        assert!(!bookmark.embeddable);
        assert_eq!(bookmark.content_hash, None);
        assert!(!vectors.has_vector(bookmark.id.unwrap()));
    }

    #[test]
    fn given_type_set_to_off_when_adding_with_request_then_embedded_and_survives_update() {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, vectors) = create_service_with_policy(policy_with_snippets_off());
        let tags = tag_set(&["_snip_"]);

        // Act: opt in
        let bookmark = service
            .add_bookmark(
                "echo in",
                Some("In"),
                None,
                Some(&tags),
                false,
                Some(true),
                None,
            )
            .unwrap();
        let id = bookmark.id.unwrap();

        // Assert
        assert!(bookmark.embeddable);
        assert!(vectors.has_vector(id));

        // Act + Assert: the opt-in is sticky, the policy only decides new bookmarks
        let updated = service.update_bookmark(bookmark, false).unwrap();
        assert!(updated.embeddable);
        assert!(vectors.has_vector(id));
    }

    #[test]
    fn given_type_set_to_always_when_adding_with_opt_out_then_still_embedded() {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, vectors) = create_service_with_recorded_vectors();
        let tags = tag_set(&["_mem_"]);

        // Act
        let bookmark = service
            .add_bookmark(
                "a fact",
                Some("Fact"),
                None,
                Some(&tags),
                false,
                Some(false),
                None,
            )
            .unwrap();

        // Assert
        assert!(bookmark.embeddable);
        assert!(vectors.has_vector(bookmark.id.unwrap()));
    }

    #[test]
    fn given_type_set_to_always_when_disabling_embedding_then_stays_embedded() {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, vectors) = create_service_with_recorded_vectors();
        let tags = tag_set(&["_mem_"]);
        let id = service
            .add_bookmark("kept", Some("Kept"), None, Some(&tags), false, None, None)
            .unwrap()
            .id
            .unwrap();

        // Act
        let updated = service.set_bookmark_embeddable(id, false).unwrap();

        // Assert
        assert!(updated.embeddable);
        assert!(vectors.has_vector(id));
    }

    #[test]
    fn given_non_embeddable_bookmark_when_tags_replaced_with_always_type_then_gets_embedded() {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, vectors) = create_service_with_recorded_vectors();
        let id = service
            .add_bookmark(
                "replace",
                Some("Replace"),
                None,
                None,
                false,
                Some(false),
                None,
            )
            .unwrap()
            .id
            .unwrap();

        // Act
        let updated = service
            .replace_bookmark_tags(id, &tag_set(&["_mem_", "fact"]))
            .unwrap();

        // Assert
        assert!(updated.embeddable);
        assert!(vectors.has_vector(id));
    }

    #[test]
    fn given_json_entry_with_unknown_blob_reference_when_loading_then_fails_naming_the_sha() {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _vectors) = create_service_with_policy(policy_with_snippets_off());
        let unknown = crate::domain::blob::sha256_hex(b"never stored");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("with-image.json");
        std::fs::write(
            &path,
            format!(
                r#"[{{"url":"![s](bkmr-blob:{unknown})","title":"I","description":"","tags":["_md_"]}}]"#
            ),
        )
        .unwrap();

        // Act
        let err = service
            .load_json_bookmarks(path.to_str().unwrap(), false, Some(false))
            .unwrap_err();

        // Assert
        assert!(err.to_string().contains(&unknown), "names the sha: {err}");
        let all = service.get_all_bookmarks(None, None).unwrap();
        assert!(
            all.iter().all(|b| !b.url.contains(&unknown)),
            "nothing written"
        );
    }

    /// A load-json file whose first entry is plain and whose second references `unknown`
    fn write_json_with_unknown_image_second(dir: &tempfile::TempDir, unknown: &str) -> String {
        let path = dir.path().join("second-has-image.json");
        std::fs::write(
            &path,
            format!(
                r#"[{{"url":"plain first entry","title":"P","description":"","tags":["_md_"]}},
                    {{"url":"![s](bkmr-blob:{unknown})","title":"I","description":"","tags":["_md_"]}}]"#
            ),
        )
        .unwrap();
        path.to_str().unwrap().to_string()
    }

    #[test]
    fn given_second_json_entry_with_unknown_blob_reference_when_loading_then_fails_before_writing_the_first(
    ) {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _vectors) = create_service_with_policy(policy_with_snippets_off());
        let unknown = crate::domain::blob::sha256_hex(b"never stored either");
        let dir = tempfile::tempdir().unwrap();
        let path = write_json_with_unknown_image_second(&dir, &unknown);

        // Act
        let err = service
            .load_json_bookmarks(&path, false, Some(false))
            .unwrap_err();

        // Assert
        assert!(err.to_string().contains(&unknown), "names the sha: {err}");
        let all = service.get_all_bookmarks(None, None).unwrap();
        assert!(
            all.iter().all(|b| b.url != "plain first entry"),
            "nothing written, not even the entry before"
        );
    }

    #[test]
    fn given_json_entry_with_unknown_blob_reference_when_loading_as_dry_run_then_fails_like_the_real_run(
    ) {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _vectors) = create_service_with_policy(policy_with_snippets_off());
        let unknown = crate::domain::blob::sha256_hex(b"never stored for dry run");
        let dir = tempfile::tempdir().unwrap();
        let path = write_json_with_unknown_image_second(&dir, &unknown);

        // Act
        let err = service
            .load_json_bookmarks(&path, true, Some(false))
            .unwrap_err();

        // Assert
        assert!(err.to_string().contains(&unknown), "names the sha: {err}");
    }

    #[test]
    fn given_export_carrying_the_image_when_loading_into_a_database_without_it_then_stores_note_and_image(
    ) {
        // Arrange: `search --json --blobs` on one machine, load-json on another
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _vectors) = create_service_with_recorded_vectors();
        let image = b"\x89PNG\r\n\x1a\n carried by the export".to_vec();
        let (note, blob) = add_image_note(&service, &image, "Exported Note");
        let export =
            write_backup_carrying(std::slice::from_ref(&note), std::slice::from_ref(&blob));
        service.purge_bookmark(note.id.unwrap()).unwrap();
        assert!(service.repository.get(&blob.sha256).unwrap().is_none());

        // Act
        let loaded = service
            .load_json_bookmarks(export.path().to_str().unwrap(), false, Some(false))
            .unwrap();

        // Assert
        assert_eq!(loaded, 1);
        let all = service.get_all_bookmarks(None, None).unwrap();
        assert!(all.iter().any(|b| b.url == note.url));
        let stored = service.repository.get(&blob.sha256).unwrap().unwrap();
        assert_eq!(stored.data, image);
    }

    #[test]
    fn given_export_carrying_altered_image_bytes_when_loading_then_fails_naming_the_sha_and_writes_nothing(
    ) {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _vectors) = create_service_with_recorded_vectors();
        let (note, blob) = add_image_note(
            &service,
            b"\x89PNG\r\n\x1a\n original export bytes",
            "Altered Export Note",
        );
        let altered = crate::domain::blob::Blob {
            data: b"\x89PNG\r\n\x1a\n altered export bytes".to_vec(),
            ..blob.clone()
        };
        let export = write_backup_carrying(std::slice::from_ref(&note), &[altered]);
        service.purge_bookmark(note.id.unwrap()).unwrap();

        // Act
        let err = service
            .load_json_bookmarks(export.path().to_str().unwrap(), false, Some(false))
            .unwrap_err();

        // Assert
        assert!(
            err.to_string().contains(&blob.sha256),
            "names the sha: {err}"
        );
        let all = service.get_all_bookmarks(None, None).unwrap();
        assert!(all.iter().all(|b| b.url != note.url), "nothing written");
        assert!(
            service.repository.get(&blob.sha256).unwrap().is_none(),
            "altered bytes never stored"
        );
    }

    #[test]
    fn given_policy_when_loading_json_then_applies_it_per_bookmark() {
        // Arrange: a file mixing an "off" and an "always" type
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, vectors) = create_service_with_policy(policy_with_snippets_off());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mixed.json");
        std::fs::write(
            &path,
            r#"[{"url":"json snippet","title":"S","description":"","tags":["_snip_"]},
                {"url":"json memory","title":"M","description":"","tags":["_mem_"]}]"#,
        )
        .unwrap();

        // Act: --no-embed cannot switch off the "always" type
        service
            .load_json_bookmarks(path.to_str().unwrap(), false, Some(false))
            .unwrap();

        // Assert
        let all = service.get_all_bookmarks(None, None).unwrap();
        let find = |url: &str| all.iter().find(|b| b.url == url).expect("loaded");
        assert!(!find("json snippet").embeddable);
        assert!(find("json memory").embeddable);
        assert!(vectors.has_vector(find("json memory").id.unwrap()));

        // Arrange + Act + Assert: without a request the "off" mode applies as well
        std::fs::write(
            &path,
            r#"[{"url":"json snippet 2","title":"S2","description":"","tags":["_snip_"]}]"#,
        )
        .unwrap();
        service
            .load_json_bookmarks(path.to_str().unwrap(), false, None)
            .unwrap();
        let all = service.get_all_bookmarks(None, None).unwrap();
        assert!(
            !all.iter()
                .find(|b| b.url == "json snippet 2")
                .unwrap()
                .embeddable
        );
    }

    #[test]
    fn given_policy_when_importing_files_then_applies_it_and_always_reaches_existing_rows() {
        use crate::infrastructure::repositories::file_import_repository::FileImportRepository;

        // Arrange: _mem_ is not yet "always" when the file is first imported with --no-embed
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let repository = Arc::new(setup_test_db());
        let vectors = Arc::new(RecordingVectorRepository::default());
        let service_with_policy = |policy: EmbeddingPolicy| {
            BookmarkServiceImpl::new(
                repository.clone(),
                Arc::new(StubEmbedder),
                vectors.clone(),
                Arc::new(FileImportRepository::new()),
            )
            .with_embedding_policy(policy)
        };
        let dir = tempfile::tempdir().unwrap();
        let memory_file = dir.path().join("memory.sh");
        std::fs::write(
            &memory_file,
            "#!/bin/bash\n# name: imported-memory\n# type: _mem_\necho one\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("snippet.sh"),
            "#!/bin/bash\n# name: imported-snippet\n# type: _snip_\necho snip\n",
        )
        .unwrap();
        let paths = vec![dir.path().to_string_lossy().to_string()];
        let before = service_with_policy(EmbeddingPolicy {
            memory: EmbeddingMode::On,
            ..policy_with_snippets_off()
        });

        // Act
        before
            .import_files(&paths, false, false, false, false, None, Some(false))
            .unwrap();

        // Assert
        let stored = |title: &str| {
            repository
                .get_all()
                .unwrap()
                .into_iter()
                .find(|b| b.title == title)
                .expect("file imported")
        };
        assert!(!stored("imported-memory").embeddable);
        assert!(!stored("imported-snippet").embeddable);

        // Act: the file changes, and _mem_ is "always" by now
        std::fs::write(
            &memory_file,
            "#!/bin/bash\n# name: imported-memory\n# type: _mem_\necho two\n",
        )
        .unwrap();
        service_with_policy(policy_with_snippets_off())
            .import_files(&paths, true, false, false, false, None, None)
            .unwrap();

        // Assert: "always" reaches the existing row, the sticky snippet is untouched
        let memory = stored("imported-memory");
        assert!(memory.embeddable);
        assert!(memory.content_hash.is_some());
        assert!(vectors.has_vector(memory.id.unwrap()));
        assert!(!stored("imported-snippet").embeddable);
    }

    #[test]
    fn given_injected_base_path_when_importing_files_then_resolves_it_without_reading_config() {
        use crate::infrastructure::repositories::file_import_repository::FileImportRepository;

        // Arrange: the base path exists only in the settings handed to the service, as with
        // `bkmr --config alt.toml`; the default config file does not define it.
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let repository = Arc::new(setup_test_db());
        let base_dir = tempfile::tempdir().unwrap();
        let scripts = base_dir.path().join("scripts");
        std::fs::create_dir_all(&scripts).unwrap();
        std::fs::write(
            scripts.join("hello.sh"),
            "#!/bin/bash\n# name: injected-base\necho hi\n",
        )
        .unwrap();
        let base_paths = HashMap::from([(
            "BKMR_INJECTED_BASE".to_string(),
            base_dir
                .path()
                .canonicalize()
                .unwrap()
                .to_string_lossy()
                .to_string(),
        )]);
        let service = BookmarkServiceImpl::new(
            repository.clone(),
            Arc::new(DummyEmbedding),
            Arc::new(RecordingVectorRepository::default()),
            Arc::new(FileImportRepository::new()),
        )
        .with_base_paths(base_paths);

        // Act: --delete-missing also resolves stored paths through the base path
        let (added, _, deleted) = service
            .import_files(
                &["scripts".to_string()],
                false,
                true,
                false,
                false,
                Some("BKMR_INJECTED_BASE"),
                Some(false),
            )
            .unwrap()
            .counts();

        // Assert
        assert_eq!((added, deleted), (1, 0));
        let stored = repository
            .get_all()
            .unwrap()
            .into_iter()
            .find(|b| b.title == "injected-base")
            .expect("file imported");
        assert_eq!(
            stored.file_path.as_deref(),
            Some("$BKMR_INJECTED_BASE/scripts/hello.sh")
        );
    }

    #[test]
    fn given_row_with_hash_but_no_vector_when_embed_bookmark_then_stores_vector_and_keeps_row() {
        // Arrange: add_bookmark stores the hash before it embeds, so a failed first embedding
        // leaves exactly this state behind
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, vectors) = create_service_with_policy(EmbeddingPolicy::default());
        let added = service
            .add_bookmark(
                "echo hashed",
                Some("hashed"),
                None,
                None,
                false,
                Some(true),
                None,
            )
            .unwrap();
        let id = added.id.unwrap();
        vectors.delete_embedding(id).unwrap();
        let before = service.get_bookmark(id).unwrap().unwrap();
        assert!(before.content_hash.is_some() && !vectors.has_vector(id));

        // Act
        let stored = service.embed_bookmark(id).unwrap();

        // Assert
        assert!(stored);
        assert!(vectors.has_vector(id));
        let after = service.get_bookmark(id).unwrap().unwrap();
        assert_eq!(
            after.updated_at, before.updated_at,
            "the row must not look edited"
        );
    }

    #[test]
    fn given_non_embeddable_bookmark_when_embed_bookmark_then_stores_nothing() {
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, vectors) = create_service_with_policy(EmbeddingPolicy::default());
        let added = service
            .add_bookmark(
                "echo off",
                Some("off"),
                None,
                None,
                false,
                Some(false),
                None,
            )
            .unwrap();
        let id = added.id.unwrap();

        let stored = service.embed_bookmark(id).unwrap();

        assert!(!stored);
        assert!(!vectors.has_vector(id));
    }

    /// A service that imports files, with `BKMR_FILES` as a configured base path for `base`
    fn file_service(
        base: &Path,
    ) -> (
        BookmarkServiceImpl<SqliteBookmarkRepository>,
        Arc<SqliteBookmarkRepository>,
    ) {
        use crate::infrastructure::repositories::file_import_repository::FileImportRepository;
        let repository = Arc::new(setup_test_db());
        let service = BookmarkServiceImpl::new(
            repository.clone(),
            Arc::new(StubEmbedder),
            Arc::new(RecordingVectorRepository::default()),
            Arc::new(FileImportRepository::new()),
        )
        .with_base_paths(HashMap::from([(
            "BKMR_FILES".to_string(),
            base.to_string_lossy().to_string(),
        )]));
        (service, repository)
    }

    fn stored_by_title(repository: &SqliteBookmarkRepository, title: &str) -> Bookmark {
        repository
            .get_all()
            .unwrap()
            .into_iter()
            .find(|b| b.title == title)
            .expect("bookmark stored")
    }

    fn import_base_dir(service: &impl BookmarkService, update: bool) -> ApplicationResult<()> {
        service
            .import_files(
                &[".".to_string()],
                update,
                false,
                false,
                false,
                Some("BKMR_FILES"),
                Some(false),
            )
            .map(|_| ())
    }

    #[test]
    fn given_base_path_bookmark_when_sync_from_file_then_keeps_portable_path() {
        // Arrange: imported as $BKMR_FILES/deploy.sh, then edited in place (bkmr edit)
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let base = tempfile::tempdir().unwrap();
        let base_path = base.path().canonicalize().unwrap();
        let file = base_path.join("deploy.sh");
        std::fs::write(&file, "#!/bin/bash\n# name: sync-keeps-path\necho one\n").unwrap();
        let (service, repository) = file_service(&base_path);
        import_base_dir(&service, false).unwrap();
        let id = stored_by_title(&repository, "sync-keeps-path").id.unwrap();
        std::fs::write(&file, "#!/bin/bash\n# name: sync-keeps-path\necho two\n").unwrap();

        // Act
        let synced = service.sync_from_file(id).unwrap();

        // Assert
        assert_eq!(synced.file_path.as_deref(), Some("$BKMR_FILES/deploy.sh"));
        assert!(synced.url.contains("echo two"), "got: {}", synced.url);
        let stored = stored_by_title(&repository, "sync-keeps-path");
        assert_eq!(stored.file_path.as_deref(), Some("$BKMR_FILES/deploy.sh"));
    }

    #[test]
    fn given_frontmatter_type_changed_when_import_update_then_type_follows_file() {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let base = tempfile::tempdir().unwrap();
        let base_path = base.path().canonicalize().unwrap();
        let file = base_path.join("tool.sh");
        std::fs::write(&file, "# name: type-on-update\n# type: _shell_\necho a\n").unwrap();
        let (service, repository) = file_service(&base_path);
        import_base_dir(&service, false).unwrap();
        std::fs::write(&file, "# name: type-on-update\n# type: _snip_\necho a\n").unwrap();

        // Act
        import_base_dir(&service, true).unwrap();

        // Assert
        let stored = stored_by_title(&repository, "type-on-update");
        assert!(stored.is_snippet(), "tags: {:?}", stored.tags);
        assert!(
            !stored.is_system_tag(SystemTag::Shell),
            "tags: {:?}",
            stored.tags
        );
    }

    #[test]
    fn given_frontmatter_type_changed_when_sync_from_file_then_type_follows_file() {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let base = tempfile::tempdir().unwrap();
        let base_path = base.path().canonicalize().unwrap();
        let file = base_path.join("tool.sh");
        std::fs::write(&file, "# name: type-on-sync\n# type: _shell_\necho a\n").unwrap();
        let (service, repository) = file_service(&base_path);
        import_base_dir(&service, false).unwrap();
        let id = stored_by_title(&repository, "type-on-sync").id.unwrap();
        std::fs::write(&file, "# name: type-on-sync\n# type: _snip_\necho a\n").unwrap();

        // Act
        let synced = service.sync_from_file(id).unwrap();

        // Assert
        assert!(synced.is_snippet(), "tags: {:?}", synced.tags);
        assert!(
            !synced.is_system_tag(SystemTag::Shell),
            "tags: {:?}",
            synced.tags
        );
    }

    #[test]
    fn given_unknown_frontmatter_type_when_import_then_fails_naming_the_file() {
        // Arrange: `snippet` is a typo for `_snip_`
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let base = tempfile::tempdir().unwrap();
        let base_path = base.path().canonicalize().unwrap();
        std::fs::write(
            base_path.join("typo.sh"),
            "# name: unknown-type-import\n# type: snippet\necho a\n",
        )
        .unwrap();
        let (service, repository) = file_service(&base_path);

        // Act
        let result = import_base_dir(&service, false);

        // Assert
        let err = result.expect_err("an unknown type must fail").to_string();
        assert!(err.contains("typo.sh"), "got: {err}");
        assert!(err.contains("snippet"), "got: {err}");
        assert!(repository
            .get_all()
            .unwrap()
            .iter()
            .all(|b| b.title != "unknown-type-import"));
    }

    #[test]
    fn given_one_file_referencing_unknown_blob_when_import_then_fails_naming_the_sha_and_writes_nothing(
    ) {
        // Arrange: two good notes around one whose image is not in this database, e.g. a notes
        // directory synced from another machine
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let base = tempfile::tempdir().unwrap();
        let base_path = base.path().canonicalize().unwrap();
        let unknown = crate::domain::blob::sha256_hex(b"stored on another machine only");
        std::fs::write(
            base_path.join("a.md"),
            "---\nname: blob-import-a\ntype: _md_\n---\nplain note a\n",
        )
        .unwrap();
        std::fs::write(
            base_path.join("b.md"),
            format!("---\nname: blob-import-b\ntype: _md_\n---\n![shot](bkmr-blob:{unknown})\n"),
        )
        .unwrap();
        std::fs::write(
            base_path.join("c.md"),
            "---\nname: blob-import-c\ntype: _md_\n---\nplain note c\n",
        )
        .unwrap();
        let (service, repository) = file_service(&base_path);

        // Act: files named one by one, so a.md is processed before b.md (a directory walk has no
        // fixed order)
        let err = service
            .import_files(
                &["a.md".to_string(), "b.md".to_string(), "c.md".to_string()],
                false,
                false,
                false,
                false,
                Some("BKMR_FILES"),
                Some(false),
            )
            .expect_err("an unknown blob must fail");

        // Assert: the variant names the sha, and no file is half-imported
        assert!(
            matches!(err, ApplicationError::Domain(DomainError::MissingBlobs(ref shas)) if shas == &vec![unknown.clone()]),
            "expected Domain(MissingBlobs([{unknown}])), got {err:?}"
        );
        assert!(
            repository
                .get_all()
                .unwrap()
                .iter()
                .all(|b| !b.title.starts_with("blob-import-")),
            "nothing written"
        );
    }

    #[test]
    fn given_one_file_referencing_unknown_blob_when_import_dry_run_then_fails_like_the_real_run() {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let base = tempfile::tempdir().unwrap();
        let base_path = base.path().canonicalize().unwrap();
        let unknown = crate::domain::blob::sha256_hex(b"stored on another machine, dry run");
        std::fs::write(
            base_path.join("note.md"),
            format!("---\nname: blob-dry-run\ntype: _md_\n---\n![shot](bkmr-blob:{unknown})\n"),
        )
        .unwrap();
        let (service, _repository) = file_service(&base_path);

        // Act: dry run
        let result = service.import_files(
            &[".".to_string()],
            false,
            false,
            true,
            false,
            Some("BKMR_FILES"),
            Some(false),
        );

        // Assert: a dry run must not report as added what the real run rejects
        let err = result.expect_err("dry run must fail like the real run");
        assert!(
            matches!(err, ApplicationError::Domain(DomainError::MissingBlobs(ref shas)) if shas == &vec![unknown.clone()]),
            "expected Domain(MissingBlobs([{unknown}])), got {err:?}"
        );
    }

    #[test]
    fn given_unknown_frontmatter_type_when_sync_from_file_then_fails_and_keeps_bookmark() {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let base = tempfile::tempdir().unwrap();
        let base_path = base.path().canonicalize().unwrap();
        let file = base_path.join("tool.sh");
        std::fs::write(
            &file,
            "# name: unknown-type-sync\n# type: _shell_\necho a\n",
        )
        .unwrap();
        let (service, repository) = file_service(&base_path);
        import_base_dir(&service, false).unwrap();
        let before = stored_by_title(&repository, "unknown-type-sync");
        std::fs::write(
            &file,
            "# name: unknown-type-sync\n# type: snippet\necho b\n",
        )
        .unwrap();

        // Act
        let result = service.sync_from_file(before.id.unwrap());

        // Assert
        let err = result.expect_err("an unknown type must fail").to_string();
        assert!(err.contains("tool.sh"), "got: {err}");
        let after = stored_by_title(&repository, "unknown-type-sync");
        assert_eq!(after.url, before.url);
        assert_eq!(after.tags, before.tags);
    }

    #[cfg(unix)]
    #[test]
    fn given_base_path_through_symlink_when_import_then_stores_base_relative_path() {
        // Arrange: the configured base path is a symlink, as /var is on macOS. The scanner
        // canonicalizes file paths, so the base must be compared canonicalized too.
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let real = tempfile::tempdir().unwrap();
        let links = tempfile::tempdir().unwrap();
        let link = links.path().join("scripts-link");
        std::os::unix::fs::symlink(real.path(), &link).unwrap();
        std::fs::write(
            real.path().join("hello.sh"),
            "# name: symlinked-base\necho hi\n",
        )
        .unwrap();
        let (service, repository) = file_service(&link);

        // Act
        import_base_dir(&service, false).unwrap();

        // Assert
        let stored = stored_by_title(&repository, "symlinked-base");
        assert_eq!(stored.file_path.as_deref(), Some("$BKMR_FILES/hello.sh"));
    }

    #[test]
    fn given_type_set_to_off_when_creating_snippet_through_lsp_then_not_embedded() {
        use crate::lsp::services::command_service::CommandService;

        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, _vectors) = create_service_with_policy(policy_with_snippets_off());
        let service = Arc::new(service);
        let commands = CommandService::with_service(service.clone());

        // Act
        commands
            .create_snippet("lsp snippet", "LSP", None, vec!["rust".to_string()])
            .unwrap();

        // Assert
        let all = service.get_all_bookmarks(None, None).unwrap();
        assert!(
            !all.iter()
                .find(|b| b.url == "lsp snippet")
                .unwrap()
                .embeddable
        );
    }

    #[test]
    fn given_type_set_to_always_when_updating_snippet_through_lsp_then_embeds_opted_out_row() {
        use crate::lsp::services::command_service::CommandService;

        // Arrange: the snippet was opted out while the policy still allowed that
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let repository = Arc::new(setup_test_db());
        let vectors = Arc::new(RecordingVectorRepository::default());
        let service_with_policy = |policy: EmbeddingPolicy| {
            Arc::new(
                BookmarkServiceImpl::new(
                    repository.clone(),
                    Arc::new(StubEmbedder),
                    vectors.clone(),
                    Arc::new(JsonImportRepository::new()),
                )
                .with_embedding_policy(policy),
            )
        };
        let before = service_with_policy(policy_with_snippets_off());
        let created = CommandService::with_service(before)
            .create_snippet("always snippet", "Always", None, vec!["rust".to_string()])
            .unwrap();
        let id = created["id"].as_i64().unwrap() as i32;
        assert!(!vectors.has_vector(id));
        let after = service_with_policy(EmbeddingPolicy {
            snippet: EmbeddingMode::Always,
            ..EmbeddingPolicy::default()
        });

        // Act
        CommandService::with_service(after.clone())
            .update_snippet(id, Some("always snippet changed"), None, None, None)
            .unwrap();

        // Assert
        assert!(after.get_bookmark(id).unwrap().unwrap().embeddable);
        assert!(vectors.has_vector(id));
    }

    #[test]
    fn given_opted_out_snippet_when_updating_through_lsp_then_stays_without_vector() {
        use crate::lsp::services::command_service::CommandService;

        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, vectors) = create_service_with_policy(policy_with_snippets_off());
        let service = Arc::new(service);
        let commands = CommandService::with_service(service.clone());
        let created = commands
            .create_snippet("off snippet", "Off", None, vec!["rust".to_string()])
            .unwrap();
        let id = created["id"].as_i64().unwrap() as i32;

        // Act
        commands
            .update_snippet(id, Some("off snippet changed"), None, None, None)
            .unwrap();

        // Assert
        let updated = service.get_bookmark(id).unwrap().unwrap();
        assert_eq!(updated.url, "off snippet changed");
        assert!(!updated.embeddable);
        assert!(!vectors.has_vector(id));
    }

    #[test]
    fn given_vector_delete_fails_when_updating_snippet_through_lsp_then_error_and_row_unchanged() {
        use crate::lsp::services::command_service::CommandService;

        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, vectors) = create_service_with_policy(policy_with_snippets_off());
        let service = Arc::new(service);
        let commands = CommandService::with_service(service.clone());
        let created = commands
            .create_snippet("fragile snippet", "Fragile", None, vec!["rust".to_string()])
            .unwrap();
        let id = created["id"].as_i64().unwrap() as i32;
        vectors
            .fail_delete
            .store(true, std::sync::atomic::Ordering::SeqCst);

        // Act
        let result = commands.update_snippet(id, None, Some("Changed"), None, None);

        // Assert
        let error = result.expect_err("a stale vector must not be ignored");
        assert!(
            error.to_string().contains("vector store unavailable"),
            "got: {error}"
        );
        assert_eq!(service.get_bookmark(id).unwrap().unwrap().title, "Fragile");
    }

    #[test]
    fn given_stale_vectors_when_pruning_then_removes_them_and_keeps_embeddable_ones() {
        // Arrange: one vector on an opted-out row, one without any row, one legitimate
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, vectors) = create_service_with_recorded_vectors();
        let opted_out = service
            .add_bookmark(
                "https://opted-out.example.com",
                Some("Opted Out"),
                None,
                None,
                false,
                Some(false),
                None,
            )
            .unwrap()
            .id
            .unwrap();
        let embedded = service
            .add_bookmark(
                "https://embedded.example.com",
                Some("Embedded"),
                None,
                None,
                false,
                Some(true),
                None,
            )
            .unwrap()
            .id
            .unwrap();
        let orphan = embedded + 1000;
        vectors.upsert_embedding(opted_out, &[0.1; 4]).unwrap();
        vectors.upsert_embedding(orphan, &[0.1; 4]).unwrap();

        // Act
        let pruned = service.prune_embeddings(false).unwrap();

        // Assert
        assert_eq!(pruned, vec![opted_out, orphan]);
        assert!(!vectors.has_vector(opted_out));
        assert!(!vectors.has_vector(orphan));
        assert!(vectors.has_vector(embedded));
    }

    #[test]
    fn given_stale_vector_when_pruning_as_dry_run_then_reports_it_and_keeps_it() {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, vectors) = create_service_with_recorded_vectors();
        let opted_out = service
            .add_bookmark(
                "https://dry-run.example.com",
                Some("Dry Run"),
                None,
                None,
                false,
                Some(false),
                None,
            )
            .unwrap()
            .id
            .unwrap();
        vectors.upsert_embedding(opted_out, &[0.1; 4]).unwrap();

        // Act
        let pruned = service.prune_embeddings(true).unwrap();

        // Assert
        assert_eq!(pruned, vec![opted_out]);
        assert!(vectors.has_vector(opted_out));
    }

    #[test]
    fn given_embedded_bookmark_when_updated_as_non_embeddable_then_removes_vector() {
        // Arrange: `bkmr edit` saving EMBEDDABLE=false reaches the service as a plain update
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let (service, vectors) = create_service_with_recorded_vectors();
        let mut bookmark = service
            .add_bookmark(
                "https://stale-vector.example.com",
                Some("Stale Vector"),
                None,
                None,
                false,
                Some(true),
                None,
            )
            .unwrap();
        let id = bookmark.id.unwrap();
        assert!(vectors.has_vector(id));

        // Act
        bookmark.set_embeddable(false);
        service.update_bookmark(bookmark, false).unwrap();

        // Assert
        assert!(!vectors.has_vector(id), "vector must not outlive the flag");
    }

    // Helper function to create a BookmarkServiceImpl with a test repository
    fn create_test_service() -> impl BookmarkService {
        use crate::infrastructure::repositories::null_vector_repository::NullVectorRepository;
        let repository = setup_test_db();
        let arc_repository = Arc::new(repository);
        let embedder = Arc::new(DummyEmbedding);
        let vector_repository = Arc::new(NullVectorRepository);
        BookmarkServiceImpl::new(
            arc_repository,
            embedder,
            vector_repository,
            Arc::new(JsonImportRepository::new()),
        )
    }

    #[test]
    fn given_valid_id_when_get_bookmark_then_returns_correct_bookmark() {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let service = create_test_service();
        let added = service
            .add_bookmark(
                "https://get-by-id.example.com",
                Some("Get By Id"),
                None,
                None,
                false,
                Some(true),
                None,
            )
            .unwrap();
        let id = added.id.unwrap();

        // Act
        let bookmark = service.get_bookmark(id).unwrap();

        // Assert
        assert!(
            bookmark.is_some(),
            "Should find the added bookmark by its ID"
        );
        let bookmark = bookmark.unwrap();
        assert_eq!(bookmark.id, Some(id));
        assert_eq!(bookmark.url, "https://get-by-id.example.com");
        assert_eq!(bookmark.title, "Get By Id");
    }

    #[test]
    fn given_invalid_id_when_get_bookmark_then_returns_none() {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let service = create_test_service();

        // Act
        let result = service.get_bookmark(999).unwrap();

        // Assert
        assert!(result.is_none(), "Should not find non-existent bookmark");
    }

    #[test]
    fn given_negative_id_when_get_bookmark_then_returns_error() {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let service = create_test_service();

        // Act
        let result = service.get_bookmark(-1);

        // Assert
        assert!(result.is_err(), "Negative ID should return error");
        match result {
            Err(ApplicationError::Validation(msg)) => {
                assert!(
                    msg.contains("Invalid bookmark ID"),
                    "Error should mention invalid ID"
                );
            }
            _ => panic!("Expected a Validation error"),
        }
    }

    #[test]
    fn given_new_bookmark_when_add_bookmark_then_creates_and_returns_bookmark() {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let service = create_test_service();
        let url = "https://newbookmark.example.com";
        let title = "New Bookmark";
        let description = "Test description";
        let mut tags = HashSet::new();
        tags.insert(Tag::new("test").unwrap());

        // Act
        let bookmark = service
            .add_bookmark(
                url,
                Some(title),
                Some(description),
                Some(&tags),
                false,
                Some(true),
                None,
            )
            .unwrap();

        // Assert
        assert!(
            bookmark.id.is_some(),
            "Bookmark should have ID after adding"
        );
        assert_eq!(bookmark.url, url);
        assert_eq!(bookmark.title, title);
        assert_eq!(bookmark.description, description);
        assert_eq!(bookmark.tags.len(), 1);
        assert!(bookmark.tags.contains(&Tag::new("test").unwrap()));

        // Verify it can be retrieved
        let retrieved = service.get_bookmark(bookmark.id.unwrap()).unwrap().unwrap();
        assert_eq!(retrieved.url, url);
    }

    #[test]
    fn given_opener_when_add_bookmark_then_persists_opener() {
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let service = create_test_service();
        let url = "https://opener-persist.example.com";
        let opener = "firefox --new-window";

        let bookmark = service
            .add_bookmark(
                url,
                Some("Opener Test"),
                Some(""),
                None,
                false,
                Some(true),
                Some(opener),
            )
            .unwrap();

        let retrieved = service.get_bookmark(bookmark.id.unwrap()).unwrap().unwrap();
        assert_eq!(retrieved.opener.as_deref(), Some(opener));
    }

    #[test]
    fn given_empty_opener_when_add_bookmark_then_stores_none() {
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let service = create_test_service();
        let url = "https://opener-empty.example.com";

        let bookmark = service
            .add_bookmark(
                url,
                Some("Empty Opener"),
                Some(""),
                None,
                false,
                Some(true),
                Some("   "),
            )
            .unwrap();

        let retrieved = service.get_bookmark(bookmark.id.unwrap()).unwrap().unwrap();
        assert!(retrieved.opener.is_none());
    }

    #[test]
    fn given_existing_url_when_add_bookmark_then_returns_error() {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let service = create_test_service();
        let existing_url = "https://duplicate.example.com";
        service
            .add_bookmark(
                existing_url,
                Some("First"),
                None,
                None,
                false,
                Some(true),
                None,
            )
            .unwrap();

        // Act
        let result = service.add_bookmark(
            existing_url,
            Some("Title"),
            Some("Description"),
            None,
            false,
            Some(true),
            None,
        );

        // Assert
        assert!(result.is_err(), "Adding duplicate URL should fail");
        match result {
            Err(ApplicationError::BookmarkExists(_, url)) => {
                assert_eq!(
                    url, existing_url,
                    "Error message should contain the existing URL"
                );
            }
            _ => panic!("Expected a BookmarkExists error"),
        }
    }

    #[test]
    fn given_existing_bookmark_when_update_fields_then_persists_changes() {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let service = create_test_service();
        let id = service
            .add_bookmark(
                "https://before-update.example.com",
                Some("Before Update"),
                Some("Before"),
                None,
                false,
                Some(true),
                None,
            )
            .unwrap()
            .id
            .unwrap();

        // Act: fetch, mutate title/description/url, save
        let mut bookmark = service.get_bookmark(id).unwrap().unwrap();
        bookmark.title = "Updated Title".to_string();
        bookmark.description = "Updated Description".to_string();
        bookmark.url = "https://updated-url.example.com".to_string();
        let updated = service.update_bookmark(bookmark, false).unwrap();

        // Assert
        assert_eq!(updated.title, "Updated Title");
        assert_eq!(updated.description, "Updated Description");
        assert_eq!(updated.url, "https://updated-url.example.com");

        // Verify persistence
        let retrieved = service.get_bookmark(id).unwrap().unwrap();
        assert_eq!(retrieved.title, "Updated Title");
        assert_eq!(retrieved.description, "Updated Description");
        assert_eq!(retrieved.url, "https://updated-url.example.com");
    }

    #[test]
    fn given_note_referencing_unknown_blob_when_adding_then_fails_with_missing_blobs() {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let service = create_test_service();
        let unknown = crate::domain::blob::sha256_hex(b"never stored, add");

        // Act
        let err = service
            .add_bookmark(
                &format!("![s](bkmr-blob:{unknown})"),
                Some("Note with lost image"),
                None,
                None,
                false,
                Some(false),
                None,
            )
            .unwrap_err();

        // Assert: the variant survives the service's context, so the CLI can explain it
        assert!(
            matches!(err, ApplicationError::Domain(DomainError::MissingBlobs(ref shas)) if shas == &vec![unknown.clone()]),
            "expected Domain(MissingBlobs([{unknown}])), got {err:?}"
        );
    }

    #[test]
    fn given_edit_referencing_unknown_blob_when_updating_then_fails_with_missing_blobs() {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let service = create_test_service();
        let id = service
            .add_bookmark(
                "https://before-image-edit.example.com",
                Some("Before Image Edit"),
                None,
                None,
                false,
                Some(false),
                None,
            )
            .unwrap()
            .id
            .unwrap();
        let unknown = crate::domain::blob::sha256_hex(b"never stored, update");

        // Act
        let mut bookmark = service.get_bookmark(id).unwrap().unwrap();
        bookmark.url = format!("![s](bkmr-blob:{unknown})");
        let err = service.update_bookmark(bookmark, false).unwrap_err();

        // Assert: the variant survives the service's context, so the CLI can explain it
        assert!(
            matches!(err, ApplicationError::Domain(DomainError::MissingBlobs(ref shas)) if shas == &vec![unknown.clone()]),
            "expected Domain(MissingBlobs([{unknown}])), got {err:?}"
        );
        let unchanged = service.get_bookmark(id).unwrap().unwrap();
        assert_eq!(unchanged.url, "https://before-image-edit.example.com");
    }

    // #[test]
    // #[serial]
    // fn given_non_existent_bookmark_when_update_content_then_returns_error() {
    //     // Arrange
    //     let _env = init_test_env();
    //     let _guard = EnvGuard::new();
    //     let service = create_test_service();
    //
    //     // Act
    //     let result = service.update_bookmark_content(999, "Title", "Description");
    //
    //     // Assert
    //     assert!(
    //         result.is_err(),
    //         "Updating non-existent bookmark should fail"
    //     );
    //     match result {
    //         Err(ApplicationError::BookmarkNotFound(id)) => {
    //             assert_eq!(id, 999);
    //         }
    //         _ => panic!("Expected a BookmarkNotFound error"),
    //     }
    // }

    #[test]
    fn given_existing_bookmark_when_replace_tags_then_replaces_all_tags() {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let service = create_test_service();
        let mut original_tags = HashSet::new();
        original_tags.insert(Tag::new("original").unwrap());
        let id = service
            .add_bookmark(
                "https://replace-tags.example.com",
                Some("Replace Tags"),
                None,
                Some(&original_tags),
                false,
                Some(true),
                None,
            )
            .unwrap()
            .id
            .unwrap();

        let mut new_tags = HashSet::new();
        new_tags.insert(Tag::new("replaced1").unwrap());
        new_tags.insert(Tag::new("replaced2").unwrap());

        // Act
        let updated = service.replace_bookmark_tags(id, &new_tags).unwrap();

        // Assert
        assert_eq!(updated.tags.len(), 2);
        assert!(updated.tags.contains(&Tag::new("replaced1").unwrap()));
        assert!(updated.tags.contains(&Tag::new("replaced2").unwrap()));

        // Verify changes were persisted
        let retrieved = service.get_bookmark(id).unwrap().unwrap();
        assert_eq!(retrieved.tags.len(), 2);
        assert!(retrieved.tags.contains(&Tag::new("replaced1").unwrap()));
        assert!(retrieved.tags.contains(&Tag::new("replaced2").unwrap()));
    }

    #[test]
    fn given_embeddable_bookmark_when_add_bookmark_then_stores_content_hash() {
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let service = create_test_service();

        let bookmark = service
            .add_bookmark(
                "https://content-hash.example.com",
                Some("Content Hash"),
                None,
                None,
                false,
                Some(true),
                None,
            )
            .unwrap();

        let stored = service.get_bookmark(bookmark.id.unwrap()).unwrap().unwrap();
        assert_eq!(
            stored.content_hash,
            Some(calc_content_hash(&stored.get_content_for_embedding()))
        );
    }

    #[test]
    fn given_non_embeddable_bookmark_when_add_bookmark_then_stores_no_content_hash() {
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let service = create_test_service();

        let bookmark = service
            .add_bookmark(
                "https://no-content-hash.example.com",
                Some("No Content Hash"),
                None,
                None,
                false,
                Some(false),
                None,
            )
            .unwrap();

        let stored = service.get_bookmark(bookmark.id.unwrap()).unwrap().unwrap();
        assert_eq!(stored.content_hash, None);
    }

    #[test]
    fn given_existing_bookmark_when_record_access_then_increments_access_count() {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let service = create_test_service();
        let id = service
            .add_bookmark(
                "https://record-access.example.com",
                Some("Record Access"),
                None,
                None,
                false,
                Some(true),
                None,
            )
            .unwrap()
            .id
            .unwrap();

        // Get original access count
        let original = service.get_bookmark(id).unwrap().unwrap();
        let original_count = original.access_count;

        // Act
        let updated = service.record_bookmark_access(id).unwrap();

        // Assert
        assert_eq!(updated.access_count, original_count + 1);

        // Verify changes were persisted
        let retrieved = service.get_bookmark(id).unwrap().unwrap();
        assert_eq!(retrieved.access_count, original_count + 1);
    }

    #[test]
    fn given_test_database_when_delete_bookmark_then_removes_bookmark() {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let service = create_test_service();

        // First add a test bookmark that we can delete
        let url = "https://todelete.example.com";
        let bookmark = service
            .add_bookmark(
                url,
                Some("To Delete"),
                Some("Description"),
                None,
                false,
                Some(true),
                None,
            )
            .unwrap();
        let id = bookmark.id.unwrap();

        // Verify it exists
        assert!(service.get_bookmark(id).unwrap().is_some());

        // Act
        let result = service.delete_bookmark(id).unwrap();

        // Assert
        assert!(result, "Delete should return true on success");

        // Verify it was deleted
        assert!(service.get_bookmark(id).unwrap().is_none());
    }

    // #[test]
    // #[serial]
    // fn given_tags_when_search_by_all_tags_then_returns_matching_bookmarks() {
    //     // Arrange
    //     let _env = init_test_env();
    //     let _guard = EnvGuard::new();
    //     let service = create_test_service();
    //
    //     // Create tags that exist in test data
    //     let mut tags = HashSet::new();
    //     tags.insert(Tag::new("aaa").unwrap());
    //     tags.insert(Tag::new("bbb").unwrap());
    //
    //     // Act
    //     let results = service.search_bookmarks_by_all_tags(&tags).unwrap();
    //
    //     // Assert
    //     assert!(
    //         !results.is_empty(),
    //         "Should find bookmarks with all specified tags"
    //     );
    //
    //     // Every result should have ALL the specified tags
    //     for bookmark in &results {
    //         assert!(bookmark.tags.contains(&Tag::new("aaa").unwrap()));
    //         assert!(bookmark.tags.contains(&Tag::new("bbb").unwrap()));
    //     }
    // }
    //
    // #[test]
    // #[serial]
    // fn given_tags_when_search_by_any_tag_then_returns_matching_bookmarks() {
    //     // Arrange
    //     let _env = init_test_env();
    //     let _guard = EnvGuard::new();
    //     let service = create_test_service();
    //
    //     // Create tags that exist in test data
    //     let mut tags = HashSet::new();
    //     tags.insert(Tag::new("aaa").unwrap());
    //     tags.insert(Tag::new("xxx").unwrap()); // different tag
    //
    //     // Act
    //     let results = service.search_bookmarks_by_any_tag(&tags).unwrap();
    //
    //     // Assert
    //     assert!(
    //         !results.is_empty(),
    //         "Should find bookmarks with any of the specified tags"
    //     );
    //
    //     // Every result should have AT LEAST ONE of the specified tags
    //     for bookmark in &results {
    //         assert!(
    //             bookmark.tags.contains(&Tag::new("aaa").unwrap())
    //                 || bookmark.tags.contains(&Tag::new("xxx").unwrap())
    //         );
    //     }
    //
    //     // Results should include more bookmarks than when searching for all tags
    //     let all_tag_results = service.search_bookmarks_by_all_tags(&tags).unwrap();
    //     assert!(results.len() >= all_tag_results.len());
    // }

    #[test]
    fn given_test_database_when_get_all_bookmarks_then_returns_all_bookmarks() {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let service = create_test_service();
        for url in [
            "https://all-1.example.com",
            "https://all-2.example.com",
            "https://all-3.example.com",
        ] {
            service
                .add_bookmark(url, Some("All"), None, None, false, Some(true), None)
                .unwrap();
        }

        // Act
        let bookmarks = service.get_all_bookmarks(None, None).unwrap();

        // Assert
        assert_eq!(
            bookmarks.len(),
            3,
            "Should return exactly the added bookmarks"
        );
    }

    #[test]
    fn given_count_when_get_random_uris_then_returns_random_selection() {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let service = create_test_service();
        // More rows than 3 * count, so the "selections differ" check below is active
        for i in 1..=20 {
            service
                .add_bookmark(
                    &format!("https://random-{i}.example.com"),
                    Some("Random"),
                    None,
                    None,
                    false,
                    Some(true),
                    None,
                )
                .unwrap();
        }
        let count = 3;

        // Act
        let bookmarks = service.get_random_uris(count).unwrap();

        // Assert
        assert_eq!(
            bookmarks.len(),
            count,
            "Should return exactly the requested number of bookmarks"
        );

        // Get another random selection and verify it's likely different
        // (This is probabilistic, so there's a small chance it could be the same)
        let another_set = service.get_random_uris(count).unwrap();

        // Convert to sets of IDs for comparison
        let first_ids: HashSet<_> = bookmarks.iter().filter_map(|b| b.id).collect();
        let second_ids: HashSet<_> = another_set.iter().filter_map(|b| b.id).collect();

        // With a decent number of bookmarks, it's very unlikely to get the same random selection twice
        // Only assert if we have enough bookmarks in the test database
        let all_bookmarks = service.get_all_bookmarks(None, None).unwrap();
        if all_bookmarks.len() > count * 3 {
            assert_ne!(
                first_ids, second_ids,
                "Random selections should typically be different"
            );
        }
    }

    #[test]
    fn given_embeddable_and_non_embeddable_bookmarks_when_get_bookmarks_without_embeddings_then_returns_only_embeddable(
    ) {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let service = create_test_service();
        let embeddable = service
            .add_bookmark(
                "https://embeddable.example.com",
                Some("Embeddable"),
                None,
                None,
                false,
                Some(true),
                None,
            )
            .unwrap();
        service
            .add_bookmark(
                "https://not-embeddable.example.com",
                Some("Not Embeddable"),
                None,
                None,
                false,
                Some(false),
                None,
            )
            .unwrap();

        // Act
        let results = service.get_bookmarks_without_embeddings().unwrap();

        // Assert
        let result_ids: Vec<i32> = results.iter().filter_map(|b| b.id).collect();
        assert_eq!(result_ids, vec![embeddable.id.unwrap()]);
        // Verify that all returned bookmarks actually don't have embeddings
        for bookmark in &results {
            assert!(
                bookmark.embedding.is_none(),
                "Returned bookmarks should not have embeddings"
            );
        }
    }

    #[test]
    fn given_bookmark_when_set_embeddable_then_updates_flag() {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();
        let service = create_test_service();

        // Create a test bookmark
        let url = "https://embeddingtest.example.com";
        let bookmark = service
            .add_bookmark(
                url,
                Some("Test Embeddable"),
                Some("Description"),
                None,
                false,
                Some(true),
                None,
            )
            .unwrap();
        let id = bookmark.id.unwrap();

        // Verify initial state — default is now true
        assert!(bookmark.embeddable, "Default should be true");

        // Act - Disable embedding
        let updated = service.set_bookmark_embeddable(id, false).unwrap();

        // Assert
        assert!(!updated.embeddable, "Flag should be updated to false");

        // Verify persistence
        let retrieved = service.get_bookmark(id).unwrap().unwrap();
        assert!(!retrieved.embeddable, "Flag should be persisted as false");

        // Act - Re-enable embedding
        let updated_again = service.set_bookmark_embeddable(id, true).unwrap();

        // Assert
        assert!(updated_again.embeddable, "Flag should be updated to true");

        // Verify persistence
        let retrieved_again = service.get_bookmark(id).unwrap().unwrap();
        assert!(
            retrieved_again.embeddable,
            "Flag should be persisted as true"
        );
    }
}
