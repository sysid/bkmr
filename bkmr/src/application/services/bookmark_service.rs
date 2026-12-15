// src/application/services/bookmark_service.rs
use crate::application::error::ApplicationResult;
use crate::domain::blob::Blob;
use crate::domain::bookmark::Bookmark;
use crate::domain::history::HistoryEntry;
use crate::domain::repositories::query::{BookmarkQuery, SortDirection};
use crate::domain::search::{HybridSearch, HybridSearchOutcome};
use crate::domain::tag::Tag;
use std::collections::HashSet;
use std::fmt::Debug;

/// A restore worked out but not written: `restore_bookmark` writes `restored` as it is
#[derive(Debug, Clone)]
pub struct RestorePreview {
    /// The saved state being brought back
    pub entry: HistoryEntry,
    /// The bookmark as it is now, `None` if it was deleted
    pub current: Option<Bookmark>,
    /// The bookmark as the restore would write it
    pub restored: Bookmark,
}

/// What `restore --from` does with one entry of a backup, decided before anything is written
#[derive(Debug, Clone)]
pub enum BackupRestoreState {
    /// Differs from the bookmark under its ID, in the named fields: the restore overwrites it
    Changed {
        current: Box<Bookmark>,
        restored: Box<Bookmark>,
        fields: Vec<&'static str>,
    },
    /// No bookmark has its ID any more: the restore adds it again under that ID
    Deleted {
        restored: Box<Bookmark>,
    },
    /// Restoring would give it the URL that bookmark `blocking_id` has now
    Conflict {
        blocking_id: i32,
    },
    /// Imported from a file, which decides its content: change or re-import the file instead
    FileBacked {
        file_path: String,
    },
    Unchanged,
    /// Not from a bkmr export, so nothing ties it to a bookmark
    NoId,
    /// Its content references images that are neither stored nor carried intact by the backup.
    /// `damaged`: the backup carries some of them, but their bytes do not match their sha.
    MissingBlobs {
        shas: Vec<String>,
        damaged: bool,
    },
}

/// One entry of a backup with what restoring it would do
#[derive(Debug, Clone)]
pub struct BackupRestoreItem {
    pub id: Option<i32>,
    /// The title in the backup
    pub title: String,
    pub state: BackupRestoreState,
    /// Images the backup carries for the restored content, stored before the bookmark is written
    pub blobs: Vec<Blob>,
}

impl BackupRestoreItem {
    /// Whether `apply_backup_restore` would write something
    pub fn is_restorable(&self) -> bool {
        matches!(
            self.state,
            BackupRestoreState::Changed { .. } | BackupRestoreState::Deleted { .. }
        )
    }
}

/// Service interface for bookmark-related operations
/// What an `import-files` run did, or with `--dry-run` would do, file by file. The service
/// reports; the CLI decides what to print.
#[derive(Debug, Default)]
pub struct ImportReport {
    /// Names of the files that become new bookmarks
    pub added: Vec<String>,
    /// Names of the changed files, with what changed: "content", "metadata" or both
    pub updated: Vec<(String, &'static str)>,
    /// Title and ID of the bookmarks whose source file is gone
    pub deleted: Vec<(String, i32)>,
}

impl ImportReport {
    /// (added, updated, deleted)
    pub fn counts(&self) -> (usize, usize, usize) {
        (self.added.len(), self.updated.len(), self.deleted.len())
    }
}

pub trait BookmarkService: Send + Sync + Debug {
    /// Add a new bookmark
    ///
    /// `opener`: optional custom open command. `Some("")` is treated as `None`
    /// so callers can pass through CLI-flag values without normalising first.
    fn add_bookmark(
        &self,
        url: &str,
        title: Option<&str>,
        description: Option<&str>,
        tags: Option<&HashSet<Tag>>,
        fetch_metadata: bool,
        embed: Option<bool>,
        opener: Option<&str>,
    ) -> ApplicationResult<Bookmark>;

    /// Decide the `embeddable` flag for a bookmark with these tags. `requested` is an explicit
    /// wish of the user; `None` applies the mode of the embedding policy.
    fn resolve_embeddable(&self, tags: &HashSet<Tag>, requested: Option<bool>) -> bool;

    /// Record that a bookmark was checked against reality just now
    fn verify_bookmark(&self, id: i32) -> ApplicationResult<()>;

    /// Delete a bookmark by ID. Its old state stays in history.
    fn delete_bookmark(&self, id: i32) -> ApplicationResult<bool>;

    /// Permanently remove a bookmark and all history stored under its ID, and the traces of deleted
    /// text from the database files, also if the ID is unknown by now. True if anything was removed
    /// under this ID. After a failure, running it again finishes the job.
    fn purge_bookmark(&self, id: i32) -> ApplicationResult<bool>;

    /// History entries, newest first, of one bookmark ID or of all bookmarks. With a tag, only
    /// entries whose saved state has that tag: the limit then counts these alone.
    fn get_history(
        &self,
        bookmark_id: Option<i32>,
        tag: Option<&Tag>,
        limit: i64,
    ) -> ApplicationResult<Vec<HistoryEntry>>;

    /// Number of history entries stored under a bookmark ID
    fn count_history(&self, bookmark_id: i32) -> ApplicationResult<usize>;

    /// Bring back the state saved in a history entry, always under the bookmark's own ID: in place
    /// if it still exists, otherwise by adding it again. A bookmark imported from a file is refused,
    /// deleted or not, because the file decides its content: its history is there to compare.
    fn restore_bookmark(&self, history_id: i32) -> ApplicationResult<Bookmark>;

    /// What `restore_bookmark` would write, without writing it. Runs the same checks, so it
    /// fails where the restore would fail, short of the write itself.
    fn preview_restore(&self, history_id: i32) -> ApplicationResult<RestorePreview>;

    /// Get a bookmark by ID
    fn get_bookmark(&self, id: i32) -> ApplicationResult<Option<Bookmark>>;

    fn set_bookmark_embeddable(&self, id: i32, embeddable: bool) -> ApplicationResult<Bookmark>;

    /// Update a bookmark's title and description
    fn update_bookmark(
        &self,
        bookmark: Bookmark,
        force_embedding: bool,
    ) -> ApplicationResult<Bookmark>;

    /// Replace all tags on a bookmark
    fn replace_bookmark_tags(&self, id: i32, tags: &HashSet<Tag>) -> ApplicationResult<Bookmark>;

    // Add a convenience method to create a query for text search

    // Replace the complex search_bookmarks method with a simpler interface
    fn search_bookmarks(&self, query: &BookmarkQuery) -> ApplicationResult<Vec<Bookmark>>;

    /// Perform hybrid search combining FTS and semantic search with RRF fusion
    fn hybrid_search(&self, search: &HybridSearch) -> ApplicationResult<HybridSearchOutcome>;

    /// Get all bookmarks
    fn get_all_bookmarks(
        &self,
        sort_direction: Option<SortDirection>,
        limit: Option<usize>,
    ) -> ApplicationResult<Vec<Bookmark>>;

    /// Random URI bookmarks with a plain http(s) URL and no custom opener, at most `count`
    fn get_random_uris(&self, count: usize) -> ApplicationResult<Vec<Bookmark>>;

    /// Get bookmarks for forced backfill (all embeddable bookmarks)
    fn get_bookmarks_for_forced_backfill(&self) -> ApplicationResult<Vec<Bookmark>>;

    /// Check if bookmarks need embedding backfilling
    fn get_bookmarks_without_embeddings(&self) -> ApplicationResult<Vec<Bookmark>>;

    /// Store a vector for an embeddable bookmark from its current text, for backfill. Returns
    /// whether a vector was stored. The row is written only when its content hash is missing
    /// or stale, so that a repair does not make the bookmark look edited.
    fn embed_bookmark(&self, id: i32) -> ApplicationResult<bool>;

    /// Get the IDs of all bookmarks that have an embedding
    fn get_embedded_ids(&self) -> ApplicationResult<HashSet<i32>>;

    /// Remove vectors that have no embeddable bookmark, and return their sorted IDs.
    /// With `dry_run` the IDs are only reported.
    fn prune_embeddings(&self, dry_run: bool) -> ApplicationResult<Vec<i32>>;

    /// Record that a bookmark was accessed
    fn record_bookmark_access(&self, id: i32) -> ApplicationResult<Bookmark>;

    /// Bulk-create bookmarks from a JSON array file. Stores full content (url, title,
    /// description, tags). Skips bookmarks whose URL already exists. Does NOT support updates,
    /// and ignores `id`: restoring an export is `plan_backup_restore`.
    /// Use case: agent bulk imports, migrations, seeding a database.
    fn load_json_bookmarks(
        &self,
        path: &str,
        dry_run: bool,
        embed: Option<bool>,
    ) -> ApplicationResult<usize>;

    /// Compare a JSON export (`bkmr search --json`) with the database, entry by entry, by ID.
    /// Writes nothing. Fails on an unreadable file or an ID the backup lists twice.
    fn plan_backup_restore(&self, path: &str) -> ApplicationResult<Vec<BackupRestoreItem>>;

    /// Write one planned entry: overwrite a changed bookmark, or add a deleted one again under
    /// its old ID. Fails for an entry that is not restorable.
    fn apply_backup_restore(&self, item: &BackupRestoreItem) -> ApplicationResult<Bookmark>;

    /// Import files from directories with frontmatter metadata. Stores full content AND
    /// tracks source file (path, mtime, hash) for smart editing and change detection.
    /// Supports incremental updates and orphan deletion. Use case: indexing script/doc
    /// directories while keeping files as the source of truth.
    fn import_files(
        &self,
        paths: &[String],
        update: bool,
        delete_missing: bool,
        dry_run: bool,
        verbose: bool,
        base_path_name: Option<&str>,
        embed: Option<bool>,
    ) -> ApplicationResult<ImportReport>;

    /// Read a file-backed bookmark's source file again and store what it says, the way
    /// `import-files --update` does. The stored file path, `$BASE/...` included, stays as it is.
    fn sync_from_file(&self, id: i32) -> ApplicationResult<Bookmark>;
}
