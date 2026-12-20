// src/infrastructure/repositories/sqlite/repository

use chrono::{DateTime, Utc};
use diesel::prelude::*;
use diesel::sql_query;
use diesel::sql_types::{Integer, Nullable, Text};
use std::collections::HashSet;
use tracing::{debug, error, info, instrument};

use super::connection::{ConnectionPool, PooledConnection};
use super::error::{SqliteRepositoryError, SqliteResult};
use crate::domain::bookmark::Bookmark;
use crate::domain::error::{DomainError, RepositoryError};
use crate::domain::history::{HistoryChange, HistoryCounts, HistoryEntry};
use crate::domain::history_retention::HistoryRetention;
use crate::domain::per_type::PerType;
use crate::domain::repositories::query::{BookmarkQuery, SortCriteria, SortDirection, SortField};
use crate::domain::repositories::repository::BookmarkRepository;
use crate::domain::search::RankedResult;
use crate::domain::system_tag::SystemTag;
use crate::domain::tag::Tag;
use crate::infrastructure::repositories::sqlite::blob_repository::{
    check_references, collect_unreferenced,
};
use crate::infrastructure::repositories::sqlite::model::DbHistoryEntry;
use crate::infrastructure::repositories::sqlite::model::{
    DbBookmark, DbBookmarkChanges, IdResult, NewBookmark, TagsFrequency,
};
use crate::infrastructure::repositories::sqlite::schema::bookmark_history;
use crate::infrastructure::repositories::sqlite::schema::bookmarks::dsl;
use diesel::connection::SimpleConnection;
use diesel::QueryableByName;

/// The content (`URL` column) of a row a `DELETE … RETURNING` removed
#[derive(Debug, QueryableByName)]
struct RemovedContent {
    #[diesel(sql_type = Text)]
    content: String,
}

/// Result row of PRAGMA wal_checkpoint. Only the first column matters here.
#[derive(Debug, QueryableByName)]
struct CheckpointResult {
    #[diesel(sql_type = diesel::sql_types::Integer)]
    busy: i32,
}

/// Saved states of deleted bookmarks, for history_counts.
#[derive(Debug, QueryableByName)]
struct DeletedHistoryCounts {
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    states: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    bookmarks: i64,
}

#[derive(Debug, QueryableByName)]
struct TableSchema {
    #[diesel(sql_type = Text)]
    name: String,
    #[diesel(sql_type = Text)]
    sql: String,
}

pub fn print_db_schema(repo: &SqliteBookmarkRepository) {
    let mut conn = repo
        .get_connection()
        .expect("Failed to get repository connection");

    let results =
        sql_query("SELECT name, sql FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .load::<TableSchema>(&mut conn)
            .expect("Failed to retrieve schema rows");

    for table in results {
        println!("TABLE: {}\n{}", table.name, table.sql);
    }
}

#[derive(Clone, Debug)]
pub struct SqliteBookmarkRepository {
    pool: ConnectionPool,
    history_retention: HistoryRetention,
}

impl SqliteBookmarkRepository {
    /// Create a new SQLite repository with the provided connection pool
    pub fn new(pool: ConnectionPool) -> Self {
        Self {
            pool,
            history_retention: HistoryRetention::default(),
        }
    }

    /// Replace the built-in history retention with the configured one.
    pub fn with_history_retention(mut self, history_retention: HistoryRetention) -> Self {
        self.history_retention = history_retention;
        self
    }

    /// Trim a bookmark's saved states to its limit: the larger of the limits of the type in its
    /// newest saved state and of its current type, if it still exists. After a change that is the
    /// type before and after it, so a change of type, maybe by mistake, keeps the states it takes
    /// to undo it; the next change applies the new type's limit. After a delete it is the type the
    /// bookmark had. Every repository write whose history trigger saves a state (update, delete)
    /// calls it in the same transaction; trim_all_history covers everything else. Returns the
    /// content of the removed states, for `collect_unreferenced`.
    fn trim_history(
        &self,
        conn: &mut SqliteConnection,
        bookmark_id: i32,
    ) -> diesel::QueryResult<Vec<String>> {
        let Some(newest_tags) = bookmark_history::table
            .filter(bookmark_history::bookmark_id.eq(bookmark_id))
            .order(bookmark_history::history_id.desc())
            .select(bookmark_history::tags)
            .first::<String>(conn)
            .optional()?
        else {
            return Ok(Vec::new()); // No history
        };
        let current_tags = dsl::bookmarks
            .filter(dsl::id.eq(bookmark_id))
            .select(dsl::tags)
            .first::<String>(conn)
            .optional()?;

        let retention = &self.history_retention;
        let mut keep = retention.for_type(SystemTag::of_stored_tags(&newest_tags));
        if let Some(current) = current_tags {
            keep = keep.max(retention.for_type(SystemTag::of_stored_tags(&current)));
        }
        Self::prune_history(conn, bookmark_id, keep)
    }

    /// Trim every bookmark's history to its limit, deleted bookmarks included: they are never
    /// written again, so a lowered limit (`_env_ = 0` for secrets) reaches their states only here.
    /// Also trims states written outside bkmr. Returns the number of states removed.
    pub fn trim_all_history(&self) -> Result<usize, DomainError> {
        let mut conn = self.get_connection()?;
        let fewest = self
            .history_retention
            .entries()
            .iter()
            .map(|(_, keep)| *keep)
            .min()
            .unwrap_or(0);

        // Read first, outside a write transaction: usually nothing is over and no lock is taken.
        // ponytail: a limit of 0 for any type makes every bookmark with history a candidate, read
        // one by one in trim_history; fine for thousands, for far more filter by type in SQL.
        let candidates: Vec<i32> = bookmark_history::table
            .group_by(bookmark_history::bookmark_id)
            .having(diesel::dsl::count_star().gt(i64::from(fewest)))
            .select(bookmark_history::bookmark_id)
            .load(&mut conn)
            .map_err(SqliteRepositoryError::DatabaseError)?;
        if candidates.is_empty() {
            return Ok(0);
        }

        let removed = conn
            .immediate_transaction::<usize, diesel::result::Error, _>(|conn| {
                let mut removed_content = Vec::new();
                for id in &candidates {
                    removed_content.extend(self.trim_history(conn, *id)?);
                }
                // Once for all bookmarks, and only if a saved state went
                if !removed_content.is_empty() {
                    collect_unreferenced(conn, &removed_content)?;
                }
                Ok(removed_content.len())
            })
            .map_err(SqliteRepositoryError::DatabaseError)?;
        debug!(removed, "Trimmed history to the configured limits");
        Ok(removed)
    }

    /// Saved states by type, and those of deleted bookmarks, for `bkmr info`.
    pub fn history_counts(&self) -> Result<HistoryCounts, DomainError> {
        use diesel::dsl::count_star;
        let mut conn = self.get_connection()?;

        // Grouped by the stored tag text, then typed the way trimming types them
        let by_tags: Vec<(String, i64)> = bookmark_history::table
            .group_by(bookmark_history::tags)
            .select((bookmark_history::tags, count_star()))
            .load(&mut conn)
            .map_err(SqliteRepositoryError::DatabaseError)?;
        let per_type = PerType::from_fn(|bookmark_type| {
            by_tags
                .iter()
                .filter(|(tags, _)| SystemTag::of_stored_tags(tags) == bookmark_type)
                .map(|(_, count)| *count as usize)
                .sum()
        });

        let deleted = sql_query(
            "SELECT COUNT(*) AS states, COUNT(DISTINCT bookmark_id) AS bookmarks
             FROM bookmark_history
             WHERE bookmark_id NOT IN (SELECT id FROM bookmarks)",
        )
        .get_result::<DeletedHistoryCounts>(&mut conn)
        .map_err(SqliteRepositoryError::DatabaseError)?;

        Ok(HistoryCounts {
            per_type,
            deleted_bookmarks: deleted.bookmarks as usize,
            deleted_states: deleted.states as usize,
        })
    }

    /// Keep only the newest `keep` saved states of a bookmark. Returns the content of the others.
    fn prune_history(
        conn: &mut SqliteConnection,
        bookmark_id: i32,
        keep: u32,
    ) -> diesel::QueryResult<Vec<String>> {
        // LIMIT 0 keeps nothing, so a limit of 0 needs no special case
        let removed = sql_query(
            "DELETE FROM bookmark_history
             WHERE bookmark_id = ?1
               AND history_id NOT IN (SELECT history_id FROM bookmark_history
                                      WHERE bookmark_id = ?1
                                      ORDER BY history_id DESC LIMIT ?2)
             RETURNING URL AS content",
        )
        .bind::<Integer, _>(bookmark_id)
        .bind::<diesel::sql_types::BigInt, _>(i64::from(keep))
        .load::<RemovedContent>(conn)?;
        Ok(removed.into_iter().map(|row| row.content).collect())
    }

    fn newest_history_id(
        conn: &mut SqliteConnection,
        bookmark_id: i32,
    ) -> diesel::QueryResult<Option<i32>> {
        bookmark_history::table
            .filter(bookmark_history::bookmark_id.eq(bookmark_id))
            .select(diesel::dsl::max(bookmark_history::history_id))
            .first(conn)
    }

    fn to_history_entry(entry: DbHistoryEntry) -> HistoryEntry {
        HistoryEntry {
            history_id: entry.history_id,
            bookmark_id: entry.bookmark_id,
            change: if entry.change == HistoryChange::Delete.as_str() {
                HistoryChange::Delete
            } else {
                HistoryChange::Update
            },
            url: entry.url,
            title: entry.metadata,
            description: entry.desc,
            tags: entry.tags,
            changed_at: DateTime::from_naive_utc_and_offset(entry.changed_at, Utc),
            embeddable: entry.embeddable,
            file_path: entry.file_path,
            file_mtime: entry.file_mtime,
            file_hash: entry.file_hash,
            opener: entry.opener,
        }
    }

    fn to_new_bookmark(bookmark: &Bookmark) -> NewBookmark {
        NewBookmark {
            url: bookmark.url.to_string(),
            metadata: bookmark.title.to_string(),
            tags: bookmark.formatted_tags(),
            desc: bookmark.description.to_string(),
            flags: bookmark.access_count,
            embedding: bookmark.embedding.clone(),
            content_hash: bookmark.content_hash.clone(),
            created_ts: bookmark.created_at.map(|dt| dt.naive_utc()),
            embeddable: bookmark.embeddable,
            file_path: bookmark.file_path.clone(),
            file_mtime: bookmark.file_mtime,
            file_hash: bookmark.file_hash.clone(),
            opener: bookmark.opener.clone(),
            accessed_at: bookmark.accessed_at.map(|dt| dt.naive_utc()),
        }
    }

    /// Create a new SQLite repository with the provided database URL
    #[instrument(skip_all, level = "debug")]
    pub fn from_url(database_url: &str) -> SqliteResult<Self> {
        let pool = super::connection::init_pool(database_url)
            .map_err(|e| e.context("initializing database connection pool"))?;
        Ok(Self::new(pool))
    }

    /// Get a connection from the pool
    #[instrument(skip_all, level = "debug")]
    pub fn get_connection(&self) -> SqliteResult<PooledConnection> {
        self.pool
            .get()
            .map_err(|e| SqliteRepositoryError::ConnectionPoolError(e.to_string()))
            .map_err(|e| e.context("getting database connection from pool"))
    }

    /// Convert a database model to a domain entity
    #[instrument(skip_all, level = "trace")]
    fn to_domain_model(&self, db_bookmark: DbBookmark) -> SqliteResult<Bookmark> {
        let updated_at =
            DateTime::<Utc>::from_naive_utc_and_offset(db_bookmark.last_update_ts, Utc);

        let created_at = db_bookmark
            .created_ts
            .map(|dt| DateTime::<Utc>::from_naive_utc_and_offset(dt, Utc));

        let accessed_at = db_bookmark
            .accessed_at
            .map(|dt| DateTime::<Utc>::from_naive_utc_and_offset(dt, Utc));

        let verified_at = db_bookmark
            .verified_at
            .map(|dt| DateTime::<Utc>::from_naive_utc_and_offset(dt, Utc));

        // Create bookmark from storage data
        Bookmark::from_storage(
            db_bookmark.id,
            db_bookmark.url,
            db_bookmark.metadata,
            db_bookmark.desc,
            db_bookmark.tags,
            db_bookmark.flags,
            created_at,
            updated_at,
            db_bookmark.embedding,
            db_bookmark.content_hash,
            db_bookmark.embeddable,
            db_bookmark.file_path,
            db_bookmark.file_mtime,
            db_bookmark.file_hash,
            db_bookmark.opener,
            accessed_at,
            verified_at,
        )
        .map_err(|e| {
            SqliteRepositoryError::ConversionError(format!(
                "Failed to create domain bookmark from DB model for ID {}: {}",
                db_bookmark.id, e
            ))
        })
    }

    /// Convert a domain entity to a database model
    #[instrument(skip_all, level = "debug")]
    fn to_db_model(&self, bookmark: &Bookmark) -> DbBookmarkChanges {
        // Create the changes with explicit Option types to ensure NULL values are handled correctly
        let changes = DbBookmarkChanges {
            url: bookmark.url.to_string(),
            metadata: bookmark.title.to_string(),
            tags: bookmark.formatted_tags(),
            desc: bookmark.description.to_string(),
            flags: bookmark.access_count,
            last_update_ts: bookmark.updated_at.naive_utc(),
            embedding: bookmark.embedding.clone(),
            content_hash: bookmark.content_hash.clone(),
            created_ts: bookmark.created_at.map(|dt| dt.naive_utc()),
            embeddable: bookmark.embeddable,
            file_path: bookmark.file_path.clone(),
            file_mtime: bookmark.file_mtime,
            file_hash: bookmark.file_hash.clone(),
            opener: bookmark.opener.clone(),
            accessed_at: bookmark.accessed_at.map(|dt| dt.naive_utc()),
        };

        debug!(
            "Created DB model changes: embedding is null: {}, content_hash is null: {}",
            changes.embedding.is_none(),
            changes.content_hash.is_none()
        );

        changes
    }
}

/// Query helpers of `search`. Kept off the domain trait: they use SQLite types.
impl SqliteBookmarkRepository {
    #[instrument(skip_all, level = "trace")]
    fn get_all_bookmark_ids(
        &self,
        conn: &mut PooledConnection,
    ) -> Result<Vec<i32>, SqliteRepositoryError> {
        let ids = dsl::bookmarks
            .select(dsl::id)
            .load::<i32>(conn)
            .map_err(SqliteRepositoryError::DatabaseError)
            .map_err(|e| e.context("loading all bookmark IDs from database"))?;

        Ok(ids)
    }

    #[instrument(skip_all, level = "trace")]
    fn get_bookmarks_by_ids(&self, ids: &[i32]) -> Result<Vec<Bookmark>, DomainError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }

        let mut conn = self
            .get_connection()
            .map_err(|e| DomainError::RepositoryError(e.into()))
            .map_err(|e| e.context("getting database connection for bulk bookmark retrieval"))?;

        let db_bookmarks = dsl::bookmarks
            .filter(dsl::id.eq_any(ids))
            .load::<DbBookmark>(&mut conn)
            .map_err(SqliteRepositoryError::DatabaseError)
            .map_err(|e| DomainError::RepositoryError(e.into()))
            .map_err(|e| e.context(format!("querying bookmarks by IDs: {:?}", ids)))?;

        let bookmarks = db_bookmarks
            .into_iter()
            .filter_map(|db_bookmark| match self.to_domain_model(db_bookmark) {
                Ok(bookmark) => Some(bookmark),
                Err(e) => {
                    error!("Failed to convert bookmark: {}", e);
                    None
                }
            })
            .collect();

        Ok(bookmarks)
    }

    // #[instrument(level = "debug")]
    // fn get_bookmarks_fts(&self, fts_query: &str) -> SqliteResult<Vec<i32>> {
    //     let mut conn = self.get_connection()?;
    //
    //     sql_query(
    //         "SELECT id FROM bookmarks_fts \
    //      WHERE bookmarks_fts MATCH ? \
    //      ORDER BY rank",
    //     )
    //     .bind::<Text, _>(fts_query)
    //     .load::<IdResult>(&mut conn)
    //     .map(|results| results.into_iter().map(|result| result.id).collect())
    //     .map_err(SqliteRepositoryError::DatabaseError)
    // }
    fn get_bookmarks_fts(&self, fts_query: &str) -> Result<Vec<i32>, SqliteRepositoryError> {
        let mut conn = self.get_connection()?;

        // Prepare the Diesel query
        let query = sql_query(
            "SELECT id FROM bookmarks_fts \
             WHERE bookmarks_fts MATCH ? \
             ORDER BY rank",
        )
        .bind::<Text, _>(fts_query);

        // Log the SQL string (substitutes parameters into the query)
        info!(
            "Executing SQL: {}",
            diesel::debug_query::<diesel::sqlite::Sqlite, _>(&query)
        );

        // Execute and transform into Vec<i32>
        let ids = query
            .load::<IdResult>(&mut conn)?
            .into_iter()
            .map(|record| record.id)
            .collect();

        Ok(ids)
    }
}

/// A URL whose default action only hands an http(s) link to the browser. A custom opener runs
/// through `sh -c`, a template can call the `shell` filter, and a local path goes to the OS
/// opener, which may execute it.
fn is_plain_web_link(url: &str, opener: Option<&str>) -> bool {
    let url = url.trim();
    let lower = url.to_ascii_lowercase();
    let is_web = lower.starts_with("http://") || lower.starts_with("https://");
    let is_template = url.contains("{{") || url.contains("{%");
    let has_opener = opener.is_some_and(|o| !o.trim().is_empty());
    is_web && !is_template && !has_opener
}

impl BookmarkRepository for SqliteBookmarkRepository {
    #[instrument(skip_all, level = "debug")]
    fn get_by_id(&self, id: i32) -> Result<Option<Bookmark>, DomainError> {
        let mut conn = self
            .get_connection()
            .map_err(|e| DomainError::RepositoryError(e.into()))
            .map_err(|e| e.context("getting database connection for bookmark lookup"))?;

        let result = dsl::bookmarks
            .filter(dsl::id.eq(id))
            .first::<DbBookmark>(&mut conn)
            .optional()
            .map_err(SqliteRepositoryError::DatabaseError)
            .map_err(|e| DomainError::RepositoryError(e.into()))
            .map_err(|e| e.context(format!("querying bookmark by ID {}", id)))?;

        match result {
            Some(db_bookmark) => {
                let bookmark = self
                    .to_domain_model(db_bookmark)
                    .map_err(|e| DomainError::RepositoryError(e.into()))
                    .map_err(|e| {
                        e.context(format!(
                            "converting database model to domain model for bookmark ID {}",
                            id
                        ))
                    })?;
                Ok(Some(bookmark))
            }
            None => Ok(None),
        }
    }

    #[instrument(skip_all, level = "debug")]
    fn get_by_url(&self, url: &str) -> Result<Option<Bookmark>, DomainError> {
        let mut conn = self
            .get_connection()
            .map_err(|e| DomainError::RepositoryError(e.into()))
            .map_err(|e| e.context("getting database connection for URL lookup"))?;

        // Escape special characters in URL for SQLite query
        let escaped_url = url.replace('\'', "''");

        let result = dsl::bookmarks
            .filter(dsl::URL.eq(escaped_url))
            .first::<DbBookmark>(&mut conn)
            .optional()
            .map_err(SqliteRepositoryError::DatabaseError)
            .map_err(|e| DomainError::RepositoryError(e.into()))
            .map_err(|e| e.context(format!("querying bookmark by URL: {}", url)))?;

        match result {
            Some(db_bookmark) => {
                let bookmark = self
                    .to_domain_model(db_bookmark)
                    .map_err(|e| DomainError::RepositoryError(e.into()))
                    .map_err(|e| {
                        e.context(format!(
                            "converting database model to domain model for URL: {}",
                            url
                        ))
                    })?;
                Ok(Some(bookmark))
            }
            None => Ok(None),
        }
    }

    #[instrument(skip_all, level = "debug")]
    fn search(&self, query: &BookmarkQuery) -> Result<Vec<Bookmark>, DomainError> {
        let mut conn = self
            .get_connection()
            .map_err(|e| DomainError::RepositoryError(e.into()))
            .map_err(|e| e.context("getting database connection for bookmark search"))?;

        // First, handle text query with FTS if present
        let bookmark_ids = if let Some(text_query) = &query.text_query {
            if !text_query.is_empty() {
                // Use FTS to get matching bookmark IDs
                debug!("Using FTS search for query: {}", text_query);
                self.get_bookmarks_fts(text_query).map_err(|e| {
                    e.context(format!("performing FTS search for query: {}", text_query))
                })?
            } else {
                // Empty text query, get all IDs
                debug!("Empty text query, retrieving all bookmark IDs");
                self.get_all_bookmark_ids(&mut conn)
                    .map_err(|e| DomainError::RepositoryError(e.into()))
                    .map_err(|e| e.context("retrieving all bookmark IDs for empty text query"))?
            }
        } else {
            // No text query, get all IDs
            debug!("No text query, retrieving all bookmark IDs");
            self.get_all_bookmark_ids(&mut conn)
                .map_err(|e| DomainError::RepositoryError(e.into()))
                .map_err(|e| e.context("retrieving all bookmark IDs for no text query"))?
        };

        // If we have no IDs after FTS, return empty result quickly
        if bookmark_ids.is_empty() {
            debug!("No matching bookmarks found for text query");
            return Ok(Vec::new());
        }

        // Fetch the complete bookmark objects for the matching IDs
        let bookmarks = self
            .get_bookmarks_by_ids(&bookmark_ids)
            .map_err(|e| e.context("fetching complete bookmark objects by IDs"))?;

        // Apply all other filters from the query
        let filtered_bookmarks = query.apply_non_text_filters(&bookmarks);

        debug!(
            "After filtering: {} bookmarks match the query",
            filtered_bookmarks.len()
        );
        Ok(filtered_bookmarks)
    }

    #[instrument(skip_all, level = "debug")]
    fn get_all(&self) -> Result<Vec<Bookmark>, DomainError> {
        let mut conn = self
            .get_connection()
            .map_err(|e| DomainError::RepositoryError(e.into()))
            .map_err(|e| e.context("getting database connection for retrieving all bookmarks"))?;

        let db_bookmarks = dsl::bookmarks
            .load::<DbBookmark>(&mut conn)
            .map_err(SqliteRepositoryError::DatabaseError)
            .map_err(|e| DomainError::RepositoryError(e.into()))
            .map_err(|e| e.context("loading all bookmarks from database"))?;

        let mut bookmarks = Vec::new();
        for db_bookmark in db_bookmarks {
            match self.to_domain_model(db_bookmark) {
                Ok(bookmark) => bookmarks.push(bookmark),
                Err(e) => error!("Failed to convert bookmark: {}", e),
            }
        }

        Ok(bookmarks)
    }

    #[instrument(skip_all, level = "debug")]
    fn add(&self, bookmark: &mut Bookmark) -> Result<(), DomainError> {
        bookmark.validate()?;
        let mut conn = self
            .get_connection()
            .map_err(|e| DomainError::RepositoryError(e.into()))
            .map_err(|e| e.context("getting database connection for adding bookmark"))?;

        // Immediate, not deferred: preparing the insert connects the FTS5 vtab behind its trigger,
        // which leaves a read transaction open. SQLite fails the later upgrade to a write at once
        // with SQLITE_BUSY, without calling the busy handler, so busy_timeout would not apply.
        conn.immediate_transaction::<_, SqliteRepositoryError, _>(|conn| {
            check_references(conn, &bookmark.url)?;
            let db_bookmark = Self::to_new_bookmark(bookmark);
            debug!("Inserting bookmark: {}", db_bookmark);

            // Insert the bookmark
            let result = diesel::insert_into(dsl::bookmarks)
                .values(&db_bookmark)
                .execute(conn)?;

            if result == 0 {
                return Err(diesel::result::Error::NotFound.into());
            }

            // Get the inserted ID
            let id = diesel::select(diesel::dsl::sql::<Integer>("last_insert_rowid()"))
                .get_result::<i32>(conn)?;

            // Update the domain entity with the new ID
            bookmark.set_id(id);

            Ok(())
        })?;

        Ok(())
    }

    #[instrument(skip_all, level = "debug")]
    fn update(&self, bookmark: &Bookmark) -> Result<(), DomainError> {
        bookmark.validate()?;
        let mut conn = self.get_connection()?;

        let id = bookmark.id.ok_or_else(|| {
            SqliteRepositoryError::OperationFailed("Bookmark has no ID".to_string())
        })?;

        let mut changes = self.to_db_model(bookmark);
        // Auto-stamp updated_at (replaces the old UpdateLastTime trigger)
        changes.last_update_ts = chrono::Utc::now().naive_utc();

        // One transaction, so that the state the trigger saves and the trim commit together.
        // Immediate for the same reason as in add: a deferred transaction that reads first cannot
        // wait for another writer and fails with "database is locked".
        let result = conn.immediate_transaction::<usize, SqliteRepositoryError, _>(|conn| {
            check_references(conn, &bookmark.url)?;
            // Keep tags stored in another form ('' or unsorted, from an older bkmr or another
            // tool) when they are the same tags: rewriting them would read as a change to the
            // history trigger.
            let stored_tags = dsl::bookmarks
                .filter(dsl::id.eq(id))
                .select(dsl::tags)
                .first::<String>(conn)
                .optional()?;
            if let Some(stored) = stored_tags {
                if Tag::parse_tags(&stored).is_ok_and(|tags| tags == bookmark.tags) {
                    changes.tags = stored;
                }
            }

            // The trigger saves a state only when something it tracks changed; trim only then.
            // A save of an unchanged bookmark (mtime, hash, embedding, verify) stays cheap.
            let newest_before = Self::newest_history_id(conn, id)?;
            let result = diesel::update(dsl::bookmarks.filter(dsl::id.eq(id)))
                .set(&changes)
                .execute(conn)?;
            if result > 0 && Self::newest_history_id(conn, id)? != newest_before {
                let removed_content = self.trim_history(conn, id)?;
                if !removed_content.is_empty() {
                    // A saved state went, maybe the last one that showed an image
                    collect_unreferenced(conn, &removed_content)?;
                }
            }
            Ok(result)
        })?;

        if result == 0 {
            return Err(SqliteRepositoryError::BookmarkNotFound(id).into());
        }

        debug!(bookmark_id = id, "Bookmark updated in database");
        Ok(())
    }

    #[instrument(skip_all, level = "debug")]
    fn record_access(&self, id: i32) -> Result<(), DomainError> {
        let mut conn = self.get_connection()?;

        // Incrementing in SQL, not read-then-write, so concurrent accesses are all counted
        let result = diesel::update(dsl::bookmarks.filter(dsl::id.eq(id)))
            .set((
                dsl::flags.eq(dsl::flags + 1),
                dsl::accessed_at.eq(chrono::Utc::now().naive_utc()),
            ))
            .execute(&mut conn)
            .map_err(SqliteRepositoryError::DatabaseError)?;

        if result == 0 {
            return Err(SqliteRepositoryError::BookmarkNotFound(id).into());
        }

        Ok(())
    }

    fn mark_verified(&self, id: i32) -> Result<(), DomainError> {
        let mut conn = self.get_connection()?;

        let result = diesel::update(dsl::bookmarks.filter(dsl::id.eq(id)))
            .set(dsl::verified_at.eq(chrono::Utc::now().naive_utc()))
            .execute(&mut conn)
            .map_err(SqliteRepositoryError::DatabaseError)?;

        if result == 0 {
            return Err(SqliteRepositoryError::BookmarkNotFound(id).into());
        }

        Ok(())
    }

    #[instrument(skip_all, level = "debug")]
    fn delete(&self, id: i32) -> Result<bool, DomainError> {
        let mut conn = self.get_connection()?;

        // Immediate for the same reason as in add: the delete trigger connects the FTS5 vtab
        let deleted = conn
            .immediate_transaction::<bool, diesel::result::Error, _>(|conn| {
                let Some(content) = diesel::delete(dsl::bookmarks.filter(dsl::id.eq(id)))
                    .returning(dsl::URL)
                    .get_result::<String>(conn)
                    .optional()?
                else {
                    return Ok(false); // No bookmark to delete
                };
                // The deleted state, now the newest saved one, decides the limit
                let mut removed_content = self.trim_history(conn, id)?;
                removed_content.push(content);
                // Always: a bookmark went, and with it maybe the last reference to an image
                collect_unreferenced(conn, &removed_content)?;
                Ok(true)
            })
            .map_err(SqliteRepositoryError::DatabaseError)?;

        if deleted {
            debug!(bookmark_id = id, "Bookmark deleted from database");
        }
        Ok(deleted)
    }

    #[instrument(skip_all, level = "debug")]
    fn purge(&self, id: i32) -> Result<bool, DomainError> {
        let mut conn = self.get_connection()?;

        let removed = conn
            .immediate_transaction::<usize, diesel::result::Error, _>(|conn| {
                // In this order: deleting the bookmark fires the trigger that writes history
                let mut removed_content: Vec<String> =
                    diesel::delete(dsl::bookmarks.filter(dsl::id.eq(id)))
                        .returning(dsl::URL)
                        .load(conn)?;
                removed_content.extend(
                    diesel::delete(
                        bookmark_history::table.filter(bookmark_history::bookmark_id.eq(id)),
                    )
                    .returning(bookmark_history::URL)
                    .load::<String>(conn)?,
                );
                if !removed_content.is_empty() {
                    // Its images go too, unless another bookmark or saved state shows them
                    collect_unreferenced(conn, &removed_content)?;
                }
                Ok(removed_content.len())
            })
            .map_err(SqliteRepositoryError::DatabaseError)?;

        Ok(removed > 0)
    }

    #[instrument(skip_all, level = "debug")]
    fn scrub(&self) -> Result<(), DomainError> {
        let mut conn = self.get_connection()?;

        // Deleted text is still in full-text index segments, freed pages and the log. Rebuilding the
        // index (merging it can keep a term as a delete key), rebuilding the file and emptying the
        // log removes it from these files. Slow for a write, but purges are rare.
        // ponytail: migration backups and other copies of the file still hold the text, which is up
        // to the user. It also runs once per purged ID; if bulk purges get slow, scrub once per
        // command instead.
        conn.batch_execute(
            "INSERT INTO bookmarks_fts(bookmarks_fts) VALUES('rebuild');
             VACUUM;",
        )
        .map_err(SqliteRepositoryError::DatabaseError)?;

        let checkpoint = diesel::sql_query("PRAGMA wal_checkpoint(TRUNCATE)")
            .get_result::<CheckpointResult>(&mut conn)
            .map_err(SqliteRepositoryError::DatabaseError)?;
        if checkpoint.busy != 0 {
            return Err(SqliteRepositoryError::OperationFailed(
                "Another process is reading the database, so deleted text can still be in its \
                 files. Close that process and run the purge again"
                    .to_string(),
            )
            .into());
        }

        Ok(())
    }

    #[instrument(skip_all, level = "debug")]
    fn reinsert(&self, bookmark: &Bookmark) -> Result<(), DomainError> {
        bookmark.validate()?;
        let id = bookmark.id.ok_or_else(|| {
            SqliteRepositoryError::OperationFailed("Bookmark has no ID".to_string())
        })?;
        let mut conn = self.get_connection()?;

        // Immediate for the same reason as in add: the insert trigger connects the FTS5 vtab
        conn.immediate_transaction::<_, SqliteRepositoryError, _>(|conn| {
            check_references(conn, &bookmark.url)?;
            Ok(diesel::insert_into(dsl::bookmarks)
                .values((dsl::id.eq(id), Self::to_new_bookmark(bookmark)))
                .execute(conn)?)
        })?;

        Ok(())
    }

    #[instrument(skip_all, level = "debug")]
    fn get_history(
        &self,
        bookmark_id: Option<i32>,
        tag: Option<&Tag>,
        limit: i64,
    ) -> Result<Vec<HistoryEntry>, DomainError> {
        let mut conn = self.get_connection()?;

        let mut query = bookmark_history::table
            .order(bookmark_history::history_id.desc())
            .limit(limit)
            .into_boxed();
        if let Some(id) = bookmark_id {
            query = query.filter(bookmark_history::bookmark_id.eq(id));
        }
        if let Some(tag) = tag {
            // Read as Tag::parse_tags reads them, so tags written outside bkmr match too. instr,
            // not LIKE: in a pattern, each underscore of a system tag matches any character.
            query = query.filter(
                diesel::dsl::sql::<diesel::sql_types::Bool>(
                    "instr(',' || lower(replace(tags, ' ', '')) || ',', ",
                )
                .bind::<Text, _>(format!(",{},", tag.value()))
                .sql(") > 0"),
            );
        }
        let entries = query
            .load::<DbHistoryEntry>(&mut conn)
            .map_err(SqliteRepositoryError::DatabaseError)?;

        Ok(entries.into_iter().map(Self::to_history_entry).collect())
    }

    #[instrument(skip_all, level = "debug")]
    fn count_history(&self, bookmark_id: i32) -> Result<usize, DomainError> {
        let mut conn = self.get_connection()?;

        let count = bookmark_history::table
            .filter(bookmark_history::bookmark_id.eq(bookmark_id))
            .count()
            .get_result::<i64>(&mut conn)
            .map_err(SqliteRepositoryError::DatabaseError)?;

        Ok(count as usize)
    }

    #[instrument(skip_all, level = "debug")]
    fn get_history_entry(&self, history_id: i32) -> Result<Option<HistoryEntry>, DomainError> {
        let mut conn = self.get_connection()?;

        let entry = bookmark_history::table
            .filter(bookmark_history::history_id.eq(history_id))
            .first::<DbHistoryEntry>(&mut conn)
            .optional()
            .map_err(SqliteRepositoryError::DatabaseError)?;

        Ok(entry.map(Self::to_history_entry))
    }

    #[instrument(skip_all, level = "trace")]
    fn get_all_tags(&self) -> Result<Vec<(Tag, usize)>, DomainError> {
        let mut conn = self.get_connection()?;

        // SQL query to extract tags and their frequencies
        let query = "
            WITH RECURSIVE split(tags, rest) AS (
                SELECT '', tags || ','
                FROM bookmarks
                UNION ALL
                SELECT substr(rest, 0, instr(rest, ',')),
                       substr(rest, instr(rest, ',') + 1)
                FROM split
                WHERE rest <> '')
            SELECT tags as tag, count(tags) as n
            FROM split
            WHERE tags <> ''
            GROUP BY tags
            ORDER BY 2 DESC;
        ";

        let tag_frequencies: Vec<TagsFrequency> = sql_query(query)
            .load(&mut conn)
            .map_err(SqliteRepositoryError::DatabaseError)?;

        // Convert to domain model
        let mut result = Vec::new();
        for tf in tag_frequencies {
            match Tag::new(&tf.tag) {
                Ok(tag) => result.push((tag, tf.n as usize)),
                Err(e) => error!("Failed to create tag '{}': {}", tf.tag, e),
            }
        }

        Ok(result)
    }

    #[instrument(skip_all, level = "debug")]
    fn get_related_tags(&self, tag: &Tag) -> Result<Vec<(Tag, usize)>, DomainError> {
        let mut conn = self.get_connection()?;

        let search_tag = format!("%,{},%", tag.value());

        // SQL query to find tags that co-occur with the given tag
        let query = "
            WITH RECURSIVE split(tags, rest) AS (
                SELECT '', tags || ','
                FROM bookmarks
                WHERE tags LIKE ?
                UNION ALL
                SELECT substr(rest, 0, instr(rest, ',')),
                       substr(rest, instr(rest, ',') + 1)
                FROM split
                WHERE rest <> '')
            SELECT tags as tag, count(tags) as n
            FROM split
            WHERE tags <> ''
            GROUP BY tags
            ORDER BY 2 DESC;
        ";

        let tag_frequencies: Vec<TagsFrequency> = sql_query(query)
            .bind::<Text, _>(search_tag)
            .load(&mut conn)
            .map_err(SqliteRepositoryError::DatabaseError)?;

        // Convert to domain model (excluding the search tag itself)
        let mut result = Vec::new();
        for tf in tag_frequencies {
            // Skip the tag we're searching for
            if tf.tag == tag.value() {
                continue;
            }

            match Tag::new(&tf.tag) {
                Ok(related_tag) => result.push((related_tag, tf.n as usize)),
                Err(e) => error!("Failed to create tag '{}': {}", tf.tag, e),
            }
        }

        Ok(result)
    }

    #[instrument(skip_all, level = "debug")]
    fn get_random_uris(&self, count: usize) -> Result<Vec<Bookmark>, DomainError> {
        let mut conn = self.get_connection()?;

        #[derive(QueryableByName, Debug)]
        #[diesel(check_for_backend(diesel::sqlite::Sqlite))]
        struct RandomRow {
            #[diesel(sql_type = Integer)]
            pub id: i32,
            #[diesel(sql_type = Text)]
            pub url: String,
            #[diesel(sql_type = Text)]
            pub tags: String,
            #[diesel(sql_type = Nullable<Text>)]
            pub opener: Option<String>,
        }

        // The type is decided in Rust by SystemTag, the single source of the system tags: a SQL
        // LIKE filter would repeat the tag list, and `_` in `_snip_` is a LIKE wildcard.
        // ponytail: reads id, url, tags and opener of every bookmark, O(n) per call. Fine for
        // interactive use at thousands of rows; if that grows, store the type in a column and
        // filter in SQL.
        let rows: Vec<RandomRow> =
            sql_query("SELECT id, URL AS url, tags, opener FROM bookmarks ORDER BY RANDOM()")
                .load(&mut conn)
                .map_err(SqliteRepositoryError::DatabaseError)?;

        let ids: Vec<i32> = rows
            .into_iter()
            .filter(|row| SystemTag::of_stored_tags(&row.tags) == SystemTag::Uri)
            .filter(|row| is_plain_web_link(&row.url, row.opener.as_deref()))
            .take(count)
            .map(|row| row.id)
            .collect();

        if ids.is_empty() {
            return Ok(Vec::new());
        }

        // Load bookmarks using query DSL
        let db_bookmarks = dsl::bookmarks
            .filter(dsl::id.eq_any(ids))
            .load::<DbBookmark>(&mut conn)
            .map_err(SqliteRepositoryError::DatabaseError)?;

        // Convert to domain models
        let bookmarks = db_bookmarks
            .into_iter()
            .filter_map(|db_bookmark| match self.to_domain_model(db_bookmark) {
                Ok(bookmark) => Some(bookmark),
                Err(e) => {
                    error!("Failed to convert bookmark: {}", e);
                    None
                }
            })
            .collect();

        Ok(bookmarks)
    }

    fn get_by_access_date(
        &self,
        direction: SortDirection,
        limit: Option<usize>,
    ) -> Result<Vec<Bookmark>, DomainError> {
        let mut query =
            BookmarkQuery::new().with_sort(SortCriteria::new(SortField::Modified, direction));
        if let Some(limit) = limit {
            query = query.with_limit(Option::from(limit));
        }
        self.search(&query)
    }

    fn get_bookmarks_fts_ranked(
        &self,
        fts_query: &str,
        filter_ids: Option<&HashSet<i32>>,
    ) -> Result<Vec<RankedResult>, DomainError> {
        let mut conn = self.get_connection().map_err(|e| {
            DomainError::RepositoryError(RepositoryError::Connection(e.to_string()))
        })?;

        let query = sql_query(
            "SELECT id FROM bookmarks_fts \
             WHERE bookmarks_fts MATCH ? \
             ORDER BY rank",
        )
        .bind::<Text, _>(fts_query);

        let ids: Vec<i32> = query
            .load::<IdResult>(&mut conn)
            .map_err(|e| DomainError::RepositoryError(RepositoryError::Query(e.to_string())))?
            .into_iter()
            .map(|record| record.id)
            .collect();

        // Enumerate to produce rank positions, optionally filtering by ID set
        let ranked: Vec<RankedResult> = ids
            .into_iter()
            .enumerate()
            .filter(|(_, id)| filter_ids.map_or(true, |ids| ids.contains(id)))
            .enumerate()
            .map(|(filtered_rank, (_, id))| RankedResult {
                bookmark_id: id,
                rank: filtered_rank,
            })
            .collect();

        Ok(ranked)
    }

    #[instrument(skip(self))]
    fn exists_by_url(&self, url: &str) -> Result<Option<i32>, DomainError> {
        Ok(self.get_by_url(url)?.and_then(|bookmark| bookmark.id))
    }

    #[instrument(skip_all, level = "debug")]
    fn get_embeddable_without_embeddings(&self) -> Result<Vec<Bookmark>, DomainError> {
        let mut conn = self.get_connection()?;

        // Query for bookmarks that are embeddable but don't have embeddings
        // Only check if embedding is NULL, ignore content_hash
        let db_bookmarks = dsl::bookmarks
            .filter(dsl::embeddable.eq(true).and(dsl::embedding.is_null()))
            .load::<DbBookmark>(&mut conn)
            .map_err(SqliteRepositoryError::DatabaseError)?;

        let mut bookmarks = Vec::new();
        for db_bookmark in db_bookmarks {
            match self.to_domain_model(db_bookmark) {
                Ok(bookmark) => bookmarks.push(bookmark),
                Err(e) => error!("Failed to convert bookmark: {}", e),
            }
        }

        Ok(bookmarks)
    }

    fn clear_all_content_hashes(&self) -> Result<(), DomainError> {
        let mut conn = self.get_connection()?;
        sql_query("UPDATE bookmarks SET content_hash = NULL")
            .execute(&mut conn)
            .map_err(|e| {
                DomainError::BookmarkOperationFailed(format!(
                    "Failed to clear content hashes: {}",
                    e
                ))
            })?;
        debug!("Cleared all content hashes");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::repositories::query::TextSearchSpecification;
    use crate::util::testing::{init_test_env, setup_test_db};
    use std::collections::HashSet;

    fn create_test_bookmark(
        title: &str,
        url: &str,
        tags: Vec<&str>,
    ) -> Result<Bookmark, DomainError> {
        let tag_set: HashSet<Tag> = tags
            .into_iter()
            .map(Tag::new)
            .collect::<Result<HashSet<_>, _>>()?;

        Bookmark::new(url, title, "Test description", tag_set)
    }

    #[test]
    fn given_new_bookmark_when_add_and_get_by_id_then_retrieves_successfully(
    ) -> Result<(), DomainError> {
        let repo = setup_test_db();

        let mut bookmark = create_test_bookmark(
            "Test Bookmark",
            "https://example.com",
            vec!["test", "example"],
        )?;

        repo.add(&mut bookmark)?;

        // Check that ID was set
        assert!(bookmark.id.is_some());

        // Get the bookmark by ID
        let retrieved = repo.get_by_id(bookmark.id.unwrap())?;

        // Verify it was retrieved correctly
        assert!(retrieved.is_some());
        let retrieved = retrieved.unwrap();
        assert_eq!(retrieved.title, "Test Bookmark");
        assert_eq!(retrieved.url, "https://example.com");

        // Check tags
        assert_eq!(retrieved.tags.len(), 2);
        assert!(retrieved.tags.contains(&Tag::new("test")?));
        assert!(retrieved.tags.contains(&Tag::new("example")?));

        Ok(())
    }

    #[test]
    fn given_bookmark_with_url_when_get_by_url_then_finds_bookmark() -> Result<(), DomainError> {
        let repo = setup_test_db();

        // Create and add a bookmark
        let mut bookmark =
            create_test_bookmark("URL Test", "https://url-test.com", vec!["url", "test"])?;

        repo.add(&mut bookmark)?;

        // Get the bookmark by URL
        let retrieved = repo.get_by_url("https://url-test.com")?;

        // Verify it was retrieved correctly
        assert!(retrieved.is_some());
        let retrieved = retrieved.unwrap();
        assert_eq!(retrieved.title, "URL Test");

        // Test with nonexistent URL
        let not_found = repo.get_by_url("https://nonexistent.com")?;
        assert!(not_found.is_none());

        Ok(())
    }

    #[test]
    fn given_multiple_system_tags_when_add_then_rejected_and_not_persisted(
    ) -> Result<(), DomainError> {
        let repo = setup_test_db();
        let mut bookmark =
            create_test_bookmark("Two types", "two-types-add-content", vec!["_mem_"])?;
        // Bypass the domain setters, as the template edit and file sync paths used to
        bookmark.tags.insert(Tag::new("_md_")?);

        let result = repo.add(&mut bookmark);

        assert!(result.is_err());
        assert!(bookmark.id.is_none());
        assert!(repo.get_by_url("two-types-add-content")?.is_none());
        Ok(())
    }

    #[test]
    fn given_multiple_system_tags_when_update_then_rejected_and_tags_unchanged(
    ) -> Result<(), DomainError> {
        let repo = setup_test_db();
        let mut bookmark =
            create_test_bookmark("Memory", "two-types-update-content", vec!["_mem_"])?;
        repo.add(&mut bookmark)?;
        let id = bookmark.id.unwrap();

        let mut tampered = bookmark.clone();
        tampered.tags.insert(Tag::new("_md_")?);
        let result = repo.update(&tampered);

        assert!(result.is_err());
        let stored = repo.get_by_id(id)?.unwrap();
        assert!(!stored.tags.contains(&Tag::new("_md_")?));
        Ok(())
    }

    #[test]
    fn given_bookmark_when_record_access_then_counts_and_keeps_updated_at(
    ) -> Result<(), DomainError> {
        let repo = setup_test_db();
        let mut bookmark =
            create_test_bookmark("Access", "https://record-access.com", vec!["access"])?;
        repo.add(&mut bookmark)?;
        let id = bookmark.id.unwrap();
        let before = repo.get_by_id(id)?.unwrap();
        assert_eq!(before.access_count, 0);
        assert!(before.accessed_at.is_none());

        repo.record_access(id)?;
        repo.record_access(id)?;

        let stored = repo.get_by_id(id)?.unwrap();
        assert_eq!(stored.access_count, 2);
        assert!(stored.accessed_at.is_some());
        assert_eq!(stored.updated_at, before.updated_at);
        Ok(())
    }

    #[test]
    fn given_unknown_id_when_record_access_then_fails() {
        let repo = setup_test_db();

        assert!(repo.record_access(i32::MAX).is_err());
    }

    #[test]
    fn given_existing_bookmark_when_update_then_changes_persist() -> Result<(), DomainError> {
        let repo = setup_test_db();

        // Create and add a bookmark
        let mut bookmark = create_test_bookmark(
            "Original Title",
            "https://update-test.com",
            vec!["original"],
        )?;

        repo.add(&mut bookmark)?;
        let id = bookmark.id.unwrap();

        // Update the bookmark
        let mut updated_tags = HashSet::new();
        updated_tags.insert(Tag::new("updated")?);

        let mut updated = bookmark.clone();
        updated.title = "Updated Title".to_string();
        updated.description = "Updated Description".to_string();
        updated.set_tags(updated_tags)?;

        repo.update(&updated)?;

        // Get the updated bookmark
        let retrieved = repo.get_by_id(id)?;
        assert!(retrieved.is_some());
        let retrieved = retrieved.unwrap();
        assert_eq!(retrieved.title, "Updated Title");
        assert_eq!(retrieved.description, "Updated Description");
        assert_eq!(retrieved.tags.len(), 1);
        assert!(retrieved.tags.contains(&Tag::new("updated")?));

        Ok(())
    }

    #[test]
    fn given_existing_bookmark_when_delete_then_removes_and_reindexes() -> Result<(), DomainError> {
        let repo = setup_test_db();

        // Add two bookmarks
        let mut bookmark1 =
            create_test_bookmark("First Bookmark", "https://first.com", vec!["test"])?;
        repo.add(&mut bookmark1)?;

        let mut bookmark2 =
            create_test_bookmark("Second Bookmark", "https://second.com", vec!["test"])?;
        repo.add(&mut bookmark2)?;

        // Directly query all bookmarks to see their state
        let all = repo.get_all()?;
        assert_eq!(all.len(), 2, "Should have 2 bookmarks before deletion");

        // Get the IDs of the bookmarks
        // let id1 = bookmark1.id.unwrap();
        let id2 = bookmark2.id.unwrap();

        // Delete first bookmark
        repo.delete(1)?;

        // Get all bookmarks again to see the updated state
        let updated = repo.get_all()?;
        assert_eq!(updated.len(), 1, "Should have 1 bookmark after deletion");

        // The remaining bookmark should still have its original ID
        assert_eq!(
            updated[0].id,
            Some(id2),
            "Remaining bookmark should keep its original ID"
        );
        assert_eq!(
            updated[0].url, "https://second.com",
            "Remaining bookmark should be the second one"
        );

        Ok(())
    }

    #[test]
    fn given_search_query_when_search_then_returns_matching_bookmarks() -> Result<(), DomainError> {
        let repo = setup_test_db();

        // Add test bookmarks
        let mut bookmark1 = create_test_bookmark(
            "Rust Programming",
            "https://rust-lang.org",
            vec!["programming", "rust"],
        )?;

        let mut bookmark2 = create_test_bookmark(
            "Python Guide",
            "https://python.org",
            vec!["programming", "python"],
        )?;

        let mut bookmark3 = create_test_bookmark(
            "Cooking Recipes",
            "https://recipes.com",
            vec!["cooking", "food"],
        )?;

        repo.add(&mut bookmark1)?;
        repo.add(&mut bookmark2)?;
        repo.add(&mut bookmark3)?;

        // Search using specification
        let query = BookmarkQuery::new()
            .with_specification(TextSearchSpecification::new("programming".to_string()));

        let results = repo.search(&query)?;
        assert_eq!(results.len(), 2);

        // Verify programming-related bookmarks are returned
        let urls: Vec<&str> = results.iter().map(|b| b.url.as_str()).collect();
        assert!(urls.contains(&"https://rust-lang.org"));
        assert!(urls.contains(&"https://python.org"));
        assert!(!urls.contains(&"https://recipes.com"));

        Ok(())
    }

    #[test]
    fn given_bookmarks_with_tags_when_get_all_tags_then_returns_unique_tags(
    ) -> Result<(), DomainError> {
        let repo = setup_test_db();

        // Add bookmarks with various tags
        let mut bookmark1 =
            create_test_bookmark("Test 1", "https://example1.com", vec!["tag1", "tag2"])?;

        let mut bookmark2 =
            create_test_bookmark("Test 2", "https://example2.com", vec!["tag2", "tag3"])?;

        repo.add(&mut bookmark1)?;
        repo.add(&mut bookmark2)?;

        // Get all tags
        let tags = repo.get_all_tags()?;

        // Verify tags and counts
        assert_eq!(tags.len(), 3);

        // Find tag2 which should have count 2
        let tag2 = tags.iter().find(|(tag, _)| tag.value() == "tag2");
        assert!(tag2.is_some());
        assert_eq!(tag2.unwrap().1, 2);

        // tag1 and tag3 should have count 1
        let tag1 = tags.iter().find(|(tag, _)| tag.value() == "tag1");
        assert!(tag1.is_some());
        assert_eq!(tag1.unwrap().1, 1);

        let tag3 = tags.iter().find(|(tag, _)| tag.value() == "tag3");
        assert!(tag3.is_some());
        assert_eq!(tag3.unwrap().1, 1);

        Ok(())
    }

    #[test]
    fn given_tag_query_when_get_related_tags_then_returns_cooccurring_tags(
    ) -> Result<(), DomainError> {
        let repo = setup_test_db();

        // Add bookmarks with related tags
        let mut bookmark1 =
            create_test_bookmark("Test 1", "https://example1.com", vec!["common", "related1"])?;

        let mut bookmark2 =
            create_test_bookmark("Test 2", "https://example2.com", vec!["common", "related2"])?;

        let mut bookmark3 =
            create_test_bookmark("Test 3", "https://example3.com", vec!["unrelated"])?;

        repo.add(&mut bookmark1)?;
        repo.add(&mut bookmark2)?;
        repo.add(&mut bookmark3)?;

        // Get tags related to "common"
        let common_tag = Tag::new("common")?;
        let related = repo.get_related_tags(&common_tag)?;

        // Should find related1 and related2
        assert_eq!(related.len(), 2);

        let tag_values: HashSet<String> = related
            .iter()
            .map(|(tag, _)| tag.value().to_string())
            .collect();

        assert!(tag_values.contains("related1"));
        assert!(tag_values.contains("related2"));
        assert!(!tag_values.contains("unrelated"));

        Ok(())
    }

    #[test]
    fn given_more_uris_than_requested_when_get_random_uris_then_returns_requested_count(
    ) -> Result<(), DomainError> {
        let repo = setup_test_db();

        // Add multiple bookmarks
        for i in 1..=5 {
            let mut bookmark = create_test_bookmark(
                &format!("Test {}", i),
                &format!("https://example{}.com", i),
                vec!["test"],
            )?;
            repo.add(&mut bookmark)?;
        }

        let random = repo.get_random_uris(2)?;

        // Verify count
        assert_eq!(random.len(), 2);

        // Verify they're valid bookmarks
        for bookmark in &random {
            assert!(bookmark.id.is_some());
            assert_eq!(SystemTag::of_bookmark(&bookmark.tags), SystemTag::Uri);
        }

        Ok(())
    }

    #[test]
    fn given_uri_and_typed_bookmarks_when_get_random_uris_then_never_returns_typed(
    ) -> Result<(), DomainError> {
        // Arrange: the seeded demo rows are in the database too, so the assertions name only
        // the bookmarks added here
        let repo = setup_test_db();
        let mut uri_ids = HashSet::new();
        for i in 1..=3 {
            let mut bookmark = create_test_bookmark(
                &format!("Random URI {}", i),
                &format!("https://random-uri-{}.example.com", i),
                vec!["random"],
            )?;
            repo.add(&mut bookmark)?;
            uri_ids.insert(bookmark.id.unwrap());
        }
        let mut typed_ids = HashSet::new();
        for system_tag in ["_shell_", "_snip_", "_mem_"] {
            let mut bookmark = create_test_bookmark(
                &format!("Typed {}", system_tag),
                &format!("echo surprise {}", system_tag),
                vec!["random", system_tag],
            )?;
            repo.add(&mut bookmark)?;
            typed_ids.insert(bookmark.id.unwrap());
        }

        // Act: ask for more than exist, so every URI bookmark is returned
        let random = repo.get_random_uris(10_000)?;

        // Assert
        let returned_ids: HashSet<i32> = random.iter().filter_map(|b| b.id).collect();
        assert!(
            uri_ids.is_subset(&returned_ids),
            "all URI bookmarks must be returned"
        );
        assert!(
            returned_ids.is_disjoint(&typed_ids),
            "shell, snippet and memory bookmarks must never be returned"
        );
        for bookmark in &random {
            assert_eq!(SystemTag::of_bookmark(&bookmark.tags), SystemTag::Uri);
        }

        Ok(())
    }

    #[test]
    fn given_uri_bookmarks_that_can_run_code_when_get_random_uris_then_only_plain_web_links(
    ) -> Result<(), DomainError> {
        // Arrange: URI bookmarks run code through a custom opener (`sh -c`), a template in the
        // URL (`| shell` filter), or a local file the OS may execute; `shell::` always fails
        let repo = setup_test_db();
        let mut plain_ids = HashSet::new();
        for url in ["https://plain.example.com", "http://plain.example.org/page"] {
            let mut bookmark = create_test_bookmark("Plain web link", url, vec!["surprise"])?;
            repo.add(&mut bookmark)?;
            plain_ids.insert(bookmark.id.unwrap());
        }
        let mut code_ids = HashSet::new();
        for url in [
            "https://templated.example.com/{{ \"touch /tmp/x\" | shell }}",
            "https://block.example.com/{% if true %}x{% endif %}",
            "~/bin/deploy.command",
            "/usr/local/bin/deploy",
            "shell::make deploy",
        ] {
            let mut bookmark = create_test_bookmark("Runs code", url, vec!["surprise"])?;
            repo.add(&mut bookmark)?;
            code_ids.insert(bookmark.id.unwrap());
        }
        let mut with_opener = create_test_bookmark(
            "Custom opener",
            "https://opener.example.com",
            vec!["surprise"],
        )?;
        with_opener.opener = Some("sh -c 'touch /tmp/x' --".to_string());
        repo.add(&mut with_opener)?;
        code_ids.insert(with_opener.id.unwrap());

        // Act: ask for more than exist, so every eligible bookmark is returned
        let random = repo.get_random_uris(10_000)?;

        // Assert
        let returned_ids: HashSet<i32> = random.iter().filter_map(|b| b.id).collect();
        assert!(
            plain_ids.is_subset(&returned_ids),
            "plain http(s) links must be returned"
        );
        assert!(
            returned_ids.is_disjoint(&code_ids),
            "bookmarks with an opener, a template, a local path or shell:: must never be returned"
        );

        Ok(())
    }

    #[test]
    fn given_url_when_exists_by_url_then_returns_existence_status() -> Result<(), DomainError> {
        let repo = setup_test_db();

        // Add a test bookmark
        let mut bookmark =
            create_test_bookmark("Test Bookmark", "https://exists-test.com", vec!["test"])?;
        repo.add(&mut bookmark)?;

        // Check existing URL
        let exists = repo.exists_by_url("https://exists-test.com")?;
        assert_eq!(exists, bookmark.id);

        // Check non-existing URL
        let not_exists = repo.exists_by_url("https://does-not-exist.com")?;
        assert_eq!(not_exists, None);

        Ok(())
    }
    //
    // #[test]
    // fn test_get_oldest_bookmarks() -> Result<(), DomainError> {
    //     let repo = setup_test_db();
    //
    //     // Create bookmarks with controlled timestamps
    //     // In a real test we'd control the timestamps more explicitly
    //     let mut bm1 = create_test_bookmark("Old 1", "https://old1.com", vec!["old"])?;
    //     std::thread::sleep(std::time::Duration::from_millis(50));
    //     let mut bm2 = create_test_bookmark("Old 2", "https://old2.com", vec!["old"])?;
    //     std::thread::sleep(std::time::Duration::from_millis(50));
    //     let mut bm3 = create_test_bookmark("New", "https://new.com", vec!["new"])?;
    //
    //     repo.add(&mut bm1)?;
    //     repo.add(&mut bm2)?;
    //     repo.add(&mut bm3)?;
    //
    //     // Get oldest 2 bookmarks
    //     let oldest = repo.get_oldest_bookmarks(2)?;
    //
    //     // Verify we got 2 bookmarks
    //     assert_eq!(oldest.len(), 2, "Should get exactly 2 bookmarks");
    //
    //     // Verify they're in the right order (oldest first)
    //     assert_eq!(
    //         oldest[0].url(),
    //         "https://old1.com",
    //         "First should be oldest"
    //     );
    //     assert_eq!(
    //         oldest[1].url(),
    //         "https://old2.com",
    //         "Second should be second oldest"
    //     );
    //
    //     Ok(())
    // }

    #[test]
    fn given_invalid_id_when_get_by_id_then_returns_none() -> Result<(), DomainError> {
        let repo = setup_test_db();

        // Try to get a bookmark with an invalid ID
        let result = repo.get_by_id(99999)?;

        // Should return None, not an error
        assert!(result.is_none(), "Get by invalid ID should return None");

        Ok(())
    }

    #[test]
    fn given_tagged_bookmarks_when_get_all_tags_as_vector_then_returns_sorted_tags(
    ) -> Result<(), DomainError> {
        let repo = setup_test_db();

        // Add bookmarks with known tags
        let mut bm1 = create_test_bookmark(
            "Tags Test 1",
            "https://tags1.com",
            vec!["aaa", "bbb", "ccc"],
        )?;
        let mut bm2 = create_test_bookmark("Tags Test 2", "https://tags2.com", vec!["xxx", "yyy"])?;

        repo.add(&mut bm1)?;
        repo.add(&mut bm2)?;

        // Get all tags
        let tags_with_counts = repo.get_all_tags()?;

        // Extract just the tag values and sort them
        let mut tag_values: Vec<String> = tags_with_counts
            .iter()
            .map(|(tag, _)| tag.value().to_string())
            .collect();
        tag_values.sort();

        // Verify expected tags are present
        assert!(tag_values.contains(&"aaa".to_string()));
        assert!(tag_values.contains(&"bbb".to_string()));
        assert!(tag_values.contains(&"ccc".to_string()));
        assert!(tag_values.contains(&"xxx".to_string()));
        assert!(tag_values.contains(&"yyy".to_string()));

        Ok(())
    }

    // Helper structure for schema check
    #[derive(QueryableByName, Debug)]
    struct TableCheckResult {
        #[diesel(sql_type = Integer)]
        pub table_exists: i32,
    }

    #[test]
    fn given_database_when_check_schema_migrations_then_verifies_existence(
    ) -> Result<(), DomainError> {
        let repo = setup_test_db();

        // We need to use direct SQL to check for the migrations table
        let mut conn = repo.get_connection().map_err(DomainError::from)?;

        // Query to check if migrations table exists - fixed SQL syntax
        let result = sql_query(
            "
        SELECT COUNT(*) as table_exists
        FROM sqlite_master
        WHERE type='table' AND name='__diesel_schema_migrations'
    ",
        )
        .get_result::<TableCheckResult>(&mut conn)
        .map_err(|e| {
            DomainError::BookmarkOperationFailed(format!("Failed to check schema: {}", e))
        })?;

        let exists = result.table_exists > 0;

        // Initially the table might not exist in a fresh test DB
        // The important thing is that the query executes correctly
        eprintln!("Schema migrations table exists: {}", exists);

        Ok(())
    }

    // Helper structure for column check
    #[derive(QueryableByName, Debug)]
    struct ColumnCheckResult {
        #[diesel(sql_type = Integer)]
        pub column_exists: i32,
    }

    #[test]
    fn given_database_when_check_embedding_column_then_verifies_existence(
    ) -> Result<(), DomainError> {
        let repo = setup_test_db();

        let mut conn = repo.get_connection().map_err(DomainError::from)?;

        // Query to check if embedding column exists
        let exists: bool = sql_query(
            "
        SELECT COUNT(*) as column_exists
        FROM pragma_table_info('bookmarks')
        WHERE name='embedding'
    ",
        )
        .get_result::<ColumnCheckResult>(&mut conn)
        .map_err(|e| {
            DomainError::BookmarkOperationFailed(format!("Failed to check column: {}", e))
        })?
        .column_exists
            > 0;

        // In a test DB the column should exist
        assert!(exists, "Embedding column should exist");

        Ok(())
    }

    #[test]
    fn given_test_environment_when_setup_test_db_then_creates_database() {
        let _ = init_test_env();
        let repo = setup_test_db();
        assert!(repo.get_connection().is_ok());
        print_db_schema(&repo);
    }

    #[test]
    fn given_bookmarks_exist_when_get_all_ids_then_returns_id_list() -> Result<(), DomainError> {
        // Arrange
        let repo = setup_test_db();
        let mut first = create_test_bookmark("First", "https://first.example.com", vec![])?;
        let mut second = create_test_bookmark("Second", "https://second.example.com", vec![])?;
        repo.add(&mut first)?;
        repo.add(&mut second)?;
        let mut conn = repo.get_connection()?;

        // Act
        let mut ids = repo.get_all_bookmark_ids(&mut conn)?;

        // Assert
        ids.sort();
        assert_eq!(ids, vec![first.id.unwrap(), second.id.unwrap()]);

        Ok(())
    }

    #[test]
    fn given_valid_ids_when_get_bookmarks_by_ids_then_returns_bookmarks() -> Result<(), DomainError>
    {
        // Arrange
        let repo = setup_test_db();
        for i in 1..=4 {
            let mut bookmark =
                create_test_bookmark("By Id", &format!("https://by-id-{i}.example.com"), vec![])?;
            repo.add(&mut bookmark)?;
        }
        let mut conn = repo.get_connection()?;

        // Get a subset of IDs (first 3 of 4)
        let all_ids = repo.get_all_bookmark_ids(&mut conn)?;
        let subset_ids: Vec<i32> = all_ids.into_iter().take(3).collect();

        // Act
        let bookmarks = repo.get_bookmarks_by_ids(&subset_ids)?;

        // Assert
        let returned_ids: HashSet<i32> = bookmarks.iter().filter_map(|b| b.id).collect();
        let expected_ids: HashSet<i32> = subset_ids.iter().copied().collect();
        assert_eq!(
            returned_ids, expected_ids,
            "Should return exactly the bookmarks for the provided IDs"
        );
        assert_eq!(bookmarks.len(), 3);

        Ok(())
    }

    #[test]
    fn given_empty_id_list_when_get_bookmarks_by_ids_then_returns_empty() -> Result<(), DomainError>
    {
        // Arrange
        let repo = setup_test_db();
        let empty_ids: Vec<i32> = Vec::new();

        // Act
        let bookmarks = repo.get_bookmarks_by_ids(&empty_ids)?;

        // Assert
        assert!(
            bookmarks.is_empty(),
            "Should return empty vector for empty IDs list"
        );

        Ok(())
    }

    #[test]
    fn given_nonexistent_ids_when_get_bookmarks_by_ids_then_returns_empty(
    ) -> Result<(), DomainError> {
        // Arrange
        let repo = setup_test_db();
        let nonexistent_ids = vec![99999, 99998, 99997]; // IDs that shouldn't exist

        // Act
        let bookmarks = repo.get_bookmarks_by_ids(&nonexistent_ids)?;

        // Assert
        assert!(
            bookmarks.is_empty(),
            "Should return empty vector for nonexistent IDs"
        );

        Ok(())
    }

    #[test]
    fn given_mixed_valid_invalid_ids_when_get_bookmarks_then_returns_valid_only(
    ) -> Result<(), DomainError> {
        // Arrange
        let repo = setup_test_db();
        for i in 1..=3 {
            let mut bookmark = create_test_bookmark(
                "Mixed Id",
                &format!("https://mixed-id-{i}.example.com"),
                vec![],
            )?;
            repo.add(&mut bookmark)?;
        }
        let mut conn = repo.get_connection()?;

        // Get some valid IDs (2 of 3)
        let valid_ids: Vec<i32> = repo
            .get_all_bookmark_ids(&mut conn)?
            .into_iter()
            .take(2)
            .collect();

        // Create a list with both valid and invalid IDs
        let mut mixed_ids = valid_ids.clone();
        mixed_ids.push(99999); // Add a nonexistent ID

        // Act
        let bookmarks = repo.get_bookmarks_by_ids(&mixed_ids)?;

        // Assert
        assert_eq!(valid_ids.len(), 2);
        assert_eq!(
            bookmarks.len(),
            valid_ids.len(),
            "Should return only bookmarks for valid IDs"
        );

        // Check that each returned bookmark has one of the valid IDs
        for bookmark in &bookmarks {
            assert!(
                valid_ids.contains(&bookmark.id.unwrap()),
                "Returned bookmark should have a valid ID"
            );
        }

        Ok(())
    }

    #[test]
    fn given_text_query_only_when_search_then_returns_matching_results() -> Result<(), DomainError>
    {
        // Arrange
        let repo = setup_test_db();
        let mut google = create_test_bookmark("Google", "https://www.google.com", vec![])?;
        let mut rust = create_test_bookmark("Rust", "https://www.rust-lang.org", vec![])?;
        repo.add(&mut google)?;
        repo.add(&mut rust)?;

        // Create a query with just a text search
        let query = BookmarkQuery::new().with_text_query(Some("Google"));

        // Act
        let results = repo.search(&query)?;

        // Assert
        assert_eq!(results.len(), 1, "Only the Google bookmark matches");
        assert_eq!(results[0].id, google.id);

        Ok(())
    }

    #[test]
    fn given_empty_text_query_when_search_then_returns_all_results() -> Result<(), DomainError> {
        // Arrange
        let repo = setup_test_db();
        let mut first = create_test_bookmark("First", "https://first.example.com", vec![])?;
        let mut second = create_test_bookmark("Second", "https://second.example.com", vec![])?;
        repo.add(&mut first)?;
        repo.add(&mut second)?;

        // Create a query with an empty text search
        let query = BookmarkQuery::new().with_text_query(Some(""));

        // Act
        let results = repo.search(&query)?;

        // Assert
        assert_eq!(
            results.len(),
            2,
            "Empty text query should return all bookmarks"
        );

        Ok(())
    }

    #[test]
    fn given_no_text_query_when_search_then_returns_all_results() -> Result<(), DomainError> {
        // Arrange
        let repo = setup_test_db();
        let mut first = create_test_bookmark("First", "https://first.example.com", vec![])?;
        let mut second = create_test_bookmark("Second", "https://second.example.com", vec![])?;
        repo.add(&mut first)?;
        repo.add(&mut second)?;

        // Create a query with no text search
        let query = BookmarkQuery::new();

        // Act
        let results = repo.search(&query)?;

        // Assert
        assert_eq!(
            results.len(),
            2,
            "No text query should return all bookmarks"
        );

        Ok(())
    }

    #[test]
    fn given_text_and_tag_filters_when_search_then_returns_filtered_results(
    ) -> Result<(), DomainError> {
        // Arrange
        let repo = setup_test_db();
        // Empty descriptions: create_test_bookmark's "Test description" would match "TEST"
        let mut text_and_tag = Bookmark::new(
            "https://one.example.com",
            "TEST entry one",
            "",
            Tag::parse_tags("aaa")?,
        )?;
        let mut text_only = Bookmark::new(
            "https://two.example.com",
            "TEST entry two",
            "",
            Tag::parse_tags("bbb")?,
        )?;
        let mut tag_only = Bookmark::new(
            "https://three.example.com",
            "Other",
            "",
            Tag::parse_tags("aaa")?,
        )?;
        repo.add(&mut text_and_tag)?;
        repo.add(&mut text_only)?;
        repo.add(&mut tag_only)?;

        let mut tags = HashSet::new();
        tags.insert(Tag::new("aaa")?);

        // Create a query with both text and tag filters
        let query = BookmarkQuery::new()
            .with_text_query(Some("TEST"))
            .with_tags_all(Some(&tags));

        // Act
        let results = repo.search(&query)?;

        // Assert: text AND tag must both match
        let result_ids: HashSet<i32> = results.iter().filter_map(|b| b.id).collect();
        assert_eq!(result_ids, HashSet::from([text_and_tag.id.unwrap()]));

        // Compare with results from a query with just the text
        let text_only_query = BookmarkQuery::new().with_text_query(Some("TEST"));
        let text_only_results = repo.search(&text_only_query)?;

        let text_only_ids: HashSet<i32> = text_only_results.iter().filter_map(|b| b.id).collect();
        assert_eq!(
            text_only_ids,
            HashSet::from([text_and_tag.id.unwrap(), text_only.id.unwrap()]),
            "Adding tag filters should narrow the text-only results"
        );

        Ok(())
    }

    #[test]
    fn given_nonmatching_text_query_when_search_then_returns_empty() -> Result<(), DomainError> {
        // Arrange
        let repo = setup_test_db();

        // Create a query with a text search that shouldn't match anything
        let query =
            BookmarkQuery::new().with_text_query(Some("ThisShouldNotMatchAnything12345XYZ"));

        // Act
        let results = repo.search(&query)?;

        // Assert
        assert!(
            results.is_empty(),
            "Non-matching text query should return empty results"
        );

        Ok(())
    }

    #[test]
    fn given_mixed_filters_when_search_then_applies_all_criteria() -> Result<(), DomainError> {
        // Arrange
        let repo = setup_test_db();
        // Empty descriptions: create_test_bookmark's "Test description" would match "TEST"
        let mut all_and_bbb = Bookmark::new(
            "https://r1.example.com",
            "TEST one",
            "",
            Tag::parse_tags("aaa,bbb")?,
        )?;
        let mut all_and_xxx = Bookmark::new(
            "https://r2.example.com",
            "TEST two",
            "",
            Tag::parse_tags("aaa,xxx")?,
        )?;
        let mut no_any_tag = Bookmark::new(
            "https://r3.example.com",
            "TEST three",
            "",
            Tag::parse_tags("aaa")?,
        )?;
        let mut no_all_tag = Bookmark::new(
            "https://r4.example.com",
            "TEST four",
            "",
            Tag::parse_tags("bbb")?,
        )?;
        let mut no_text = Bookmark::new(
            "https://r5.example.com",
            "Other",
            "",
            Tag::parse_tags("aaa,bbb")?,
        )?;
        for bookmark in [
            &mut all_and_bbb,
            &mut all_and_xxx,
            &mut no_any_tag,
            &mut no_all_tag,
            &mut no_text,
        ] {
            repo.add(bookmark)?;
        }

        // Create a complex query with multiple filter types
        let mut all_tags = HashSet::new();
        all_tags.insert(Tag::new("aaa")?);

        let mut any_tags = HashSet::new();
        any_tags.insert(Tag::new("bbb")?);
        any_tags.insert(Tag::new("xxx")?);

        let query = BookmarkQuery::new()
            .with_text_query(Some("TEST"))
            .with_tags_all(Some(&all_tags))
            .with_tags_any(Some(&any_tags))
            .with_sort(SortCriteria::new(
                SortField::Modified,
                SortDirection::Descending,
            ))
            .with_limit(Some(5));

        // Act
        let results = repo.search(&query)?;

        // Assert: text, "all" tag and one of the "any" tags must match
        let result_ids: HashSet<i32> = results.iter().filter_map(|b| b.id).collect();
        assert_eq!(
            result_ids,
            HashSet::from([all_and_bbb.id.unwrap(), all_and_xxx.id.unwrap()])
        );

        // Should respect the limit
        assert!(
            results.len() <= 5,
            "Results should respect the limit parameter"
        );

        // If there are multiple results, they should be in descending order
        if results.len() > 1 {
            for i in 0..results.len() - 1 {
                assert!(
                    results[i].updated_at >= results[i + 1].updated_at,
                    "Results should be sorted in descending order"
                );
            }
        }

        Ok(())
    }

    #[test]
    fn given_bookmark_with_content_hash_when_clear_all_hashes_then_all_null(
    ) -> Result<(), DomainError> {
        let repo = setup_test_db();

        let mut bookmark =
            create_test_bookmark("Hash Test", "https://hash-test.com", vec!["test"])?;
        bookmark.content_hash = Some(vec![1, 2, 3, 4]);
        repo.add(&mut bookmark)?;

        let mut bookmark2 =
            create_test_bookmark("Hash Test 2", "https://hash-test2.com", vec!["test"])?;
        bookmark2.content_hash = Some(vec![5, 6, 7, 8]);
        repo.add(&mut bookmark2)?;

        // Verify hashes are set
        let before = repo.get_by_id(bookmark.id.unwrap())?.unwrap();
        assert!(before.content_hash.is_some());

        // Clear all hashes
        repo.clear_all_content_hashes()?;

        // Verify all hashes are now NULL
        let after1 = repo.get_by_id(bookmark.id.unwrap())?.unwrap();
        let after2 = repo.get_by_id(bookmark2.id.unwrap())?.unwrap();
        assert!(after1.content_hash.is_none());
        assert!(after2.content_hash.is_none());

        Ok(())
    }

    #[test]
    fn given_memory_when_changed_and_deleted_then_history_keeps_each_state(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let repo = SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?;
        let mut memory = create_test_bookmark("Port", "Runs on 5432", vec!["_mem_", "fact"])?;
        repo.add(&mut memory)?;
        let id = memory.id.unwrap();

        memory.url = "Runs on 5433".to_string();
        repo.update(&memory)?;
        repo.delete(id)?;

        let history = repo.get_history(Some(id), None, 10)?;
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].change, HistoryChange::Delete);
        assert_eq!(history[0].url, "Runs on 5433");
        assert_eq!(history[1].change, HistoryChange::Update);
        assert_eq!(history[1].url, "Runs on 5432");
        assert_eq!(history[1].title, "Port");
        assert_eq!(history[1].description, "Test description");
        assert_eq!(history[1].tags, ",_mem_,fact,");
        Ok(())
    }

    #[test]
    fn given_history_of_several_types_when_counting_then_counts_by_type_and_deleted(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let repo = SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?;
        let mut memory = create_test_bookmark("Port", "Runs on 5430", vec!["_mem_"])?;
        repo.add(&mut memory)?;
        memory.url = "Runs on 5431".to_string();
        repo.update(&memory)?;
        memory.url = "Runs on 5432".to_string();
        repo.update(&memory)?;
        let mut snippet = create_test_bookmark("Snip", "echo 1", vec!["_snip_"])?;
        repo.add(&mut snippet)?;
        snippet.url = "echo 2".to_string();
        repo.update(&snippet)?;
        let mut env = create_test_bookmark("Env", "export A=1", vec!["_env_"])?;
        repo.add(&mut env)?;
        env.url = "export A=2".to_string();
        repo.update(&env)?;
        repo.delete(env.id.unwrap())?;

        let counts = repo.history_counts()?;

        assert_eq!(counts.per_type.memory, 2);
        assert_eq!(counts.per_type.snippet, 1);
        assert_eq!(counts.per_type.env, 2);
        assert_eq!(counts.per_type.uri, 0);
        // The env bookmark is gone: its change and its delete are left
        assert_eq!(counts.deleted_bookmarks, 1);
        assert_eq!(counts.deleted_states, 2);
        Ok(())
    }

    #[test]
    fn given_memory_limit_when_memory_changed_more_often_then_keeps_only_newest_states(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let repo = SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?
            .with_history_retention(HistoryRetention {
                memory: 3,
                ..HistoryRetention::default()
            });
        let mut memory = create_test_bookmark("Port", "Runs on 5430", vec!["_mem_"])?;
        repo.add(&mut memory)?;
        let id = memory.id.unwrap();

        for port in 5431..=5435 {
            memory.url = format!("Runs on {port}");
            repo.update(&memory)?;
        }

        // Five changes saved the states 5430..5434; the three newest survive
        let urls: Vec<String> = repo
            .get_history(Some(id), None, 100)?
            .into_iter()
            .map(|entry| entry.url)
            .collect();
        assert_eq!(urls, ["Runs on 5434", "Runs on 5433", "Runs on 5432"]);
        Ok(())
    }

    #[test]
    fn given_zero_limit_when_memory_changed_then_keeps_no_history() -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let repo = SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?
            .with_history_retention(HistoryRetention {
                memory: 0,
                ..HistoryRetention::default()
            });
        let mut memory = create_test_bookmark("Port", "Runs on 5432", vec!["_mem_"])?;
        repo.add(&mut memory)?;

        memory.url = "Runs on 5433".to_string();
        repo.update(&memory)?;

        assert_eq!(repo.count_history(memory.id.unwrap())?, 0);
        Ok(())
    }

    #[test]
    fn given_zero_limit_when_memory_deleted_then_nothing_is_left_to_restore(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let repo = SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?
            .with_history_retention(HistoryRetention {
                memory: 0,
                ..HistoryRetention::default()
            });
        let mut memory = create_test_bookmark("Port", "Runs on 5432", vec!["_mem_"])?;
        repo.add(&mut memory)?;
        let id = memory.id.unwrap();

        assert!(repo.delete(id)?);

        assert_eq!(repo.count_history(id)?, 0);
        Ok(())
    }

    #[test]
    fn given_limit_of_two_when_memory_deleted_then_delete_state_is_kept_as_newest(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let repo = SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?
            .with_history_retention(HistoryRetention {
                memory: 2,
                ..HistoryRetention::default()
            });
        let mut memory = create_test_bookmark("Port", "Runs on 5431", vec!["_mem_"])?;
        repo.add(&mut memory)?;
        let id = memory.id.unwrap();
        memory.url = "Runs on 5432".to_string();
        repo.update(&memory)?;
        memory.url = "Runs on 5433".to_string();
        repo.update(&memory)?;

        repo.delete(id)?;

        let history = repo.get_history(Some(id), None, 100)?;
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].change, HistoryChange::Delete);
        assert_eq!(history[0].url, "Runs on 5433");
        assert_eq!(history[1].url, "Runs on 5432");
        Ok(())
    }

    #[test]
    fn given_snippet_retagged_as_memory_when_updated_then_memory_limit_applies(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let repo = SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?
            .with_history_retention(HistoryRetention {
                snippet: 1,
                memory: 3,
                ..HistoryRetention::default()
            });
        let mut bookmark = create_test_bookmark("Note", "v0", vec!["_snip_"])?;
        repo.add(&mut bookmark)?;
        let id = bookmark.id.unwrap();
        for version in 1..=4 {
            bookmark.url = format!("v{version}");
            repo.update(&bookmark)?;
        }
        assert_eq!(repo.count_history(id)?, 1);

        // The limit is that of the type after the write: 2 states fit under _mem_ = 3, where the
        // snippet limit would leave 1
        bookmark.tags = [Tag::new("_mem_")?].into_iter().collect();
        bookmark.url = "v5".to_string();
        repo.update(&bookmark)?;

        assert_eq!(repo.count_history(id)?, 2);
        Ok(())
    }

    #[test]
    fn given_memory_retagged_to_type_without_history_when_updated_then_memory_history_survives(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let repo = SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?
            .with_history_retention(HistoryRetention {
                uri: 0,
                memory: 10,
                ..HistoryRetention::default()
            });
        let mut memory = create_test_bookmark("Port", "Runs on 5431", vec!["_mem_", "fact"])?;
        repo.add(&mut memory)?;
        let id = memory.id.unwrap();
        memory.url = "Runs on 5432".to_string();
        repo.update(&memory)?;

        // Removing _mem_ by mistake makes it a uri, which keeps no history. The write that changes
        // the type must not destroy the states it would take to undo it.
        memory.tags = [Tag::new("fact")?].into_iter().collect();
        repo.update(&memory)?;

        let history = repo.get_history(Some(id), None, 100)?;
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].tags, ",_mem_,fact,");
        assert_eq!(history[0].url, "Runs on 5432");
        Ok(())
    }

    #[test]
    fn given_memory_with_tag_bkmr_cannot_read_when_deleted_then_memory_limit_applies(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let repo = SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?
            .with_history_retention(HistoryRetention {
                uri: 0,
                memory: 10,
                ..HistoryRetention::default()
            });
        let mut memory = create_test_bookmark("Port", "Runs on 5432", vec!["_mem_"])?;
        repo.add(&mut memory)?;
        let id = memory.id.unwrap();
        // Another tool writes a tag with a space, which bkmr cannot parse
        rusqlite::Connection::open(&db_path)
            .unwrap()
            .execute_batch("UPDATE bookmarks SET tags = ',_mem_,bad tag,'")
            .unwrap();

        repo.delete(id)?;

        // The state from the outside write and the delete state: still a memory, so restorable
        let history = repo.get_history(Some(id), None, 100)?;
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].change, HistoryChange::Delete);
        Ok(())
    }

    #[test]
    fn given_memory_limit_when_snippet_deleted_then_snippet_limit_applies(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let repo = SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?
            .with_history_retention(HistoryRetention {
                snippet: 1,
                memory: 5,
                ..HistoryRetention::default()
            });
        let mut snippet = create_test_bookmark("Note", "v1", vec!["_snip_"])?;
        repo.add(&mut snippet)?;
        let id = snippet.id.unwrap();
        snippet.url = "v2".to_string();
        repo.update(&snippet)?;

        repo.delete(id)?;

        let history = repo.get_history(Some(id), None, 100)?;
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].change, HistoryChange::Delete);
        Ok(())
    }

    #[test]
    fn given_limit_when_one_bookmark_changed_often_then_other_bookmarks_keep_their_history(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let repo = SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?
            .with_history_retention(HistoryRetention {
                memory: 2,
                ..HistoryRetention::default()
            });
        let mut busy = create_test_bookmark("Busy", "busy v0", vec!["_mem_"])?;
        let mut quiet = create_test_bookmark("Quiet", "quiet v0", vec!["_mem_"])?;
        repo.add(&mut busy)?;
        repo.add(&mut quiet)?;
        quiet.url = "quiet v1".to_string();
        repo.update(&quiet)?;
        quiet.url = "quiet v2".to_string();
        repo.update(&quiet)?;

        for version in 1..=4 {
            busy.url = format!("busy v{version}");
            repo.update(&busy)?;
        }

        assert_eq!(repo.count_history(busy.id.unwrap())?, 2);
        assert_eq!(repo.count_history(quiet.id.unwrap())?, 2);
        Ok(())
    }

    #[test]
    fn given_history_beyond_the_limit_when_bookmark_saved_unchanged_then_history_is_left_alone(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let db_path = db_path.to_str().unwrap();
        // States saved under a higher limit, as by an older bkmr without retention
        let generous =
            SqliteBookmarkRepository::from_url(db_path)?.with_history_retention(HistoryRetention {
                memory: 100,
                ..HistoryRetention::default()
            });
        let mut memory = create_test_bookmark("Port", "v0", vec!["_mem_"])?;
        generous.add(&mut memory)?;
        let id = memory.id.unwrap();
        for version in 1..=15 {
            memory.url = format!("v{version}");
            generous.update(&memory)?;
        }

        // A save that changes nothing saves no state, so it does not trim either: that is the
        // job of trim_all_history at startup
        let repo = SqliteBookmarkRepository::from_url(db_path)?;
        repo.update(&memory)?;

        assert_eq!(repo.count_history(id)?, 15);
        Ok(())
    }

    #[test]
    fn given_history_beyond_the_limit_when_trimming_all_history_then_each_bookmark_keeps_its_limit(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let db_path = db_path.to_str().unwrap();
        let generous =
            SqliteBookmarkRepository::from_url(db_path)?.with_history_retention(HistoryRetention {
                memory: 100,
                ..HistoryRetention::default()
            });
        let mut memory = create_test_bookmark("Port", "v0", vec!["_mem_"])?;
        generous.add(&mut memory)?;
        let id = memory.id.unwrap();
        for version in 1..=15 {
            memory.url = format!("v{version}");
            generous.update(&memory)?;
        }

        let repo = SqliteBookmarkRepository::from_url(db_path)?;
        let removed = repo.trim_all_history()?;

        assert_eq!(removed, 5);
        assert_eq!(repo.count_history(id)?, 10);
        assert_eq!(repo.get_history(Some(id), None, 1)?[0].url, "v14");
        Ok(())
    }

    #[test]
    fn given_deleted_env_bookmark_when_its_limit_is_lowered_to_zero_then_trimming_removes_its_states(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let db_path = db_path.to_str().unwrap();
        let before = SqliteBookmarkRepository::from_url(db_path)?;
        let mut secret = create_test_bookmark("Token", "export TOKEN=v1", vec!["_env_"])?;
        let mut note = create_test_bookmark("Note", "https://example.com/v1", vec!["topic"])?;
        before.add(&mut secret)?;
        before.add(&mut note)?;
        secret.url = "export TOKEN=v2".to_string();
        before.update(&secret)?;
        before.delete(secret.id.unwrap())?;
        note.url = "https://example.com/v2".to_string();
        before.update(&note)?;

        // A deleted bookmark is never written again, so only the sweep reaches its states
        let after =
            SqliteBookmarkRepository::from_url(db_path)?.with_history_retention(HistoryRetention {
                env: 0,
                ..HistoryRetention::default()
            });
        after.trim_all_history()?;

        assert_eq!(after.count_history(secret.id.unwrap())?, 0);
        assert_eq!(after.count_history(note.id.unwrap())?, 1);
        Ok(())
    }

    #[test]
    fn given_memory_just_retagged_to_type_without_history_when_trimming_all_then_its_history_survives(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let repo = SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?
            .with_history_retention(HistoryRetention {
                uri: 0,
                memory: 10,
                ..HistoryRetention::default()
            });
        let mut memory = create_test_bookmark("Port", "Runs on 5431", vec!["_mem_", "fact"])?;
        repo.add(&mut memory)?;
        let id = memory.id.unwrap();
        memory.url = "Runs on 5432".to_string();
        repo.update(&memory)?;
        memory.tags = [Tag::new("fact")?].into_iter().collect();
        repo.update(&memory)?;

        // The next start must not take away the undo the retagging write kept
        repo.trim_all_history()?;

        assert_eq!(repo.count_history(id)?, 2);
        Ok(())
    }

    #[test]
    fn given_memory_when_written_outside_bkmr_then_history_keeps_the_old_state(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let repo = SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?;
        let mut memory = create_test_bookmark("Port", "Runs on 5432", vec!["_mem_"])?;
        repo.add(&mut memory)?;

        // An older binary or a bulk rewrite does not go through this repository
        rusqlite::Connection::open(&db_path)
            .unwrap()
            .execute_batch("UPDATE bookmarks SET URL = 'Runs on 5433'")
            .unwrap();

        let history = repo.get_history(memory.id, None, 10)?;
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].url, "Runs on 5432");
        Ok(())
    }

    #[test]
    fn given_any_type_when_changed_and_deleted_then_history_keeps_each_state(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let repo = SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?;
        // No type is special: a plain delete can be undone, delete --force removes for good
        for (index, tag) in ["_env_", "_snip_", "_shell_", "_md_", "plain"]
            .iter()
            .enumerate()
        {
            let url = format!("https://example.com/{index}");
            let mut bookmark = create_test_bookmark("Other", &url, vec![*tag])?;
            repo.add(&mut bookmark)?;

            bookmark.url = format!("{url}/changed");
            repo.update(&bookmark)?;
            repo.delete(bookmark.id.unwrap())?;
        }

        assert_eq!(repo.get_history(None, None, 100)?.len(), 10);
        Ok(())
    }

    #[test]
    fn given_bookmark_without_tags_when_written_outside_bkmr_then_history_keeps_the_old_state(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let repo = SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?;
        let writer = rusqlite::Connection::open(&db_path).unwrap();
        writer
            .execute_batch(
                "INSERT INTO bookmarks (URL, metadata, tags, desc, flags)
                 VALUES ('untagged', 'title', '', '', 0);
                 UPDATE bookmarks SET URL = 'untagged changed';
                 DELETE FROM bookmarks;",
            )
            .unwrap();

        assert_eq!(repo.get_history(None, None, 100)?.len(), 2);
        Ok(())
    }

    #[test]
    fn given_bookmark_when_only_opener_changes_then_history_keeps_the_old_opener(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let repo = SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?;
        let mut bookmark = create_test_bookmark("Doc", "https://example.com/doc", vec!["plain"])?;
        bookmark.opener = Some("less {}".to_string());
        repo.add(&mut bookmark)?;

        bookmark.opener = Some("bat {}".to_string());
        repo.update(&bookmark)?;

        let history = repo.get_history(bookmark.id, None, 10)?;
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].opener.as_deref(), Some("less {}"));
        Ok(())
    }

    #[test]
    fn given_bookmark_when_only_file_path_changes_then_history_keeps_the_old_path(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let repo = SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?;
        let mut bookmark = create_test_bookmark("Script", "echo hi", vec!["_shell_"])?;
        bookmark.file_path = Some("/scripts/old.sh".to_string());
        repo.add(&mut bookmark)?;

        bookmark.file_path = Some("/scripts/new.sh".to_string());
        repo.update(&bookmark)?;

        let history = repo.get_history(bookmark.id, None, 10)?;
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].file_path.as_deref(), Some("/scripts/old.sh"));
        Ok(())
    }

    #[test]
    fn given_bookmark_when_verified_or_only_file_stamp_changes_then_no_history_entry(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let repo = SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?;
        let mut bookmark = create_test_bookmark("Script", "echo hi", vec!["_shell_"])?;
        bookmark.file_path = Some("/scripts/a.sh".to_string());
        bookmark.file_mtime = Some(1);
        bookmark.file_hash = Some("aaa".to_string());
        repo.add(&mut bookmark)?;
        let id = bookmark.id.unwrap();

        // A touched file with the same content changes only its stamp, not what the bookmark says
        repo.mark_verified(id)?;
        bookmark.file_mtime = Some(2);
        bookmark.file_hash = Some("bbb".to_string());
        repo.update(&bookmark)?;

        assert!(repo.get_history(Some(id), None, 10)?.is_empty());
        Ok(())
    }

    #[test]
    fn given_bookmark_read_before_verify_when_saved_after_then_the_stamp_stays(
    ) -> Result<(), DomainError> {
        let repo = setup_test_db();
        let mut bookmark = create_test_bookmark("Stale", "https://stale-read.com", vec!["x"])?;
        repo.add(&mut bookmark)?;
        let id = bookmark.id.unwrap();
        let mut read_earlier = repo.get_by_id(id)?.unwrap();
        assert!(read_earlier.verified_at.is_none());

        repo.mark_verified(id)?;
        read_earlier.description = "changed".to_string();
        repo.update(&read_earlier)?;

        assert!(repo.get_by_id(id)?.unwrap().verified_at.is_some());
        Ok(())
    }

    #[test]
    fn given_unknown_id_when_mark_verified_then_not_found() {
        let repo = setup_test_db();

        assert!(repo.mark_verified(9999).is_err());
    }

    #[test]
    fn given_other_writer_active_when_stamp_or_access_on_fresh_connection_then_waits_and_succeeds(
    ) -> Result<(), DomainError> {
        // Single statements: outside a transaction no read snapshot stays open, so busy_timeout
        // applies. Wrapping one in a deferred transaction makes this fail with "database is locked".
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let db_path = db_path.to_str().unwrap();
        let mut bookmark = create_test_bookmark("Busy", "https://example.com/busy", vec!["test"])?;
        SqliteBookmarkRepository::from_url(db_path)?.add(&mut bookmark)?;
        let id = bookmark.id.unwrap();

        let repo = SqliteBookmarkRepository::from_url(db_path)?;
        let holder = hold_write_lock_briefly(db_path);
        let result = repo.mark_verified(id);
        holder.join().unwrap();
        result?;

        let repo = SqliteBookmarkRepository::from_url(db_path)?;
        let holder = hold_write_lock_briefly(db_path);
        let result = repo.record_access(id);
        holder.join().unwrap();
        result?;

        let stored = repo.get_by_id(id)?.unwrap();
        assert!(stored.verified_at.is_some());
        assert_eq!(stored.access_count, 1);
        Ok(())
    }

    #[test]
    fn given_concurrent_accesses_when_recorded_then_every_access_is_counted(
    ) -> Result<(), DomainError> {
        const THREADS: usize = 4;
        const ACCESSES_PER_THREAD: usize = 25;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let repo = SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?;
        let mut bookmark = create_test_bookmark("Busy", "https://example.com/busy", vec!["test"])?;
        repo.add(&mut bookmark)?;
        let id = bookmark.id.unwrap();

        let repo = std::sync::Arc::new(repo);
        let workers: Vec<_> = (0..THREADS)
            .map(|worker| {
                let repo = std::sync::Arc::clone(&repo);
                std::thread::spawn(move || {
                    for access in 0..ACCESSES_PER_THREAD {
                        repo.record_access(id).map_err(|error| {
                            format!("worker {worker}, access {access}: {error:?}")
                        })?;
                    }
                    Ok::<(), String>(())
                })
            })
            .collect();
        let failures: Vec<_> = workers
            .into_iter()
            .filter_map(|worker| worker.join().expect("access worker panicked").err())
            .collect();
        assert!(
            failures.is_empty(),
            "record_access failed:\n{}",
            failures.join("\n")
        );

        let stored = repo.get_by_id(id)?.unwrap();
        assert_eq!(stored.access_count as usize, THREADS * ACCESSES_PER_THREAD);
        Ok(())
    }

    #[test]
    fn given_memory_when_saved_unchanged_then_no_history_entry() -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let repo = SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?;
        let mut memory = create_test_bookmark("Port", "Runs on 5432", vec!["_mem_"])?;
        repo.add(&mut memory)?;
        let id = memory.id.unwrap();

        // Writes that do not change what the bookmark says
        repo.update(&memory)?;
        repo.record_access(id)?;
        memory.content_hash = Some(vec![1, 2, 3]);
        repo.update(&memory)?;

        assert!(repo.get_history(Some(id), None, 10)?.is_empty());
        Ok(())
    }

    #[test]
    fn given_tags_stored_in_another_form_when_saved_with_the_same_tags_then_no_history_entry(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let repo = SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?;
        // Written by an older bkmr or another tool: no commas, unsorted, padded, upper case
        let writer = rusqlite::Connection::open(&db_path).unwrap();
        writer
            .execute_batch(
                "INSERT INTO bookmarks (URL, metadata, tags, desc, flags)
                 VALUES ('untagged', 'title', '', '', 0);
                 INSERT INTO bookmarks (URL, metadata, tags, desc, flags)
                 VALUES ('unsorted', 'title', ' Zeta , alpha', '', 0);",
            )
            .unwrap();

        // A full-row save such as backfill storing the content hash
        for id in [1, 2] {
            let mut bookmark = repo.get_by_id(id)?.unwrap();
            bookmark.content_hash = Some(vec![1, 2, 3]);
            repo.update(&bookmark)?;
        }

        assert!(repo.get_history(None, None, 10)?.is_empty());
        Ok(())
    }

    #[test]
    fn given_tags_stored_in_another_form_when_a_tag_really_changes_then_history_keeps_the_old_state(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let repo = SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?;
        let writer = rusqlite::Connection::open(&db_path).unwrap();
        writer
            .execute(
                "INSERT INTO bookmarks (URL, metadata, tags, desc, flags)
                 VALUES ('unsorted', 'title', ' Zeta , alpha', '', 0)",
                [],
            )
            .unwrap();
        let mut bookmark = repo.get_by_id(1)?.unwrap();

        bookmark.tags = HashSet::from([Tag::new("alpha")?]);
        repo.update(&bookmark)?;

        let history = repo.get_history(Some(1), None, 10)?;
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].tags, " Zeta , alpha");
        let stored: String = writer
            .query_row("SELECT tags FROM bookmarks WHERE id = 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(stored, ",alpha,");
        Ok(())
    }

    #[test]
    fn given_many_newer_entries_of_other_types_when_filtered_by_tag_then_the_old_entry_is_found(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let repo = SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?;
        let mut memory = create_test_bookmark("Port", "Runs on 5432", vec!["_mem_"])?;
        repo.add(&mut memory)?;
        repo.delete(memory.id.unwrap())?;
        let mut snippet = create_test_bookmark("Snip", "echo 0", vec!["_snip_"])?;
        repo.add(&mut snippet)?;
        for n in 1..=5 {
            snippet.url = format!("echo {n}");
            repo.update(&snippet)?;
        }

        let memories = repo.get_history(None, Some(&Tag::new("_mem_")?), 2)?;

        assert_eq!(memories.len(), 1);
        assert_eq!(memories[0].bookmark_id, memory.id.unwrap());
        assert_eq!(
            repo.get_history(None, None, 2)?[0].bookmark_id,
            snippet.id.unwrap()
        );
        Ok(())
    }

    #[test]
    fn given_tags_written_outside_bkmr_when_filtered_by_tag_then_matched_like_bkmr_reads_them(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let repo = SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?;
        let writer = rusqlite::Connection::open(&db_path).unwrap();
        // Tag::parse_tags reads the first two as containing _mem_. In a LIKE pattern, each
        // underscore of _mem_ would match any character, so xmemx must not match.
        writer
            .execute_batch(
                "INSERT INTO bookmarks (URL, metadata, tags, desc, flags)
                 VALUES ('a', 'title', ' _MEM_ ,fact', '', 0);
                 INSERT INTO bookmarks (URL, metadata, tags, desc, flags)
                 VALUES ('b', 'title', '_mem_', '', 0);
                 INSERT INTO bookmarks (URL, metadata, tags, desc, flags)
                 VALUES ('c', 'title', ',xmemx,', '', 0);
                 DELETE FROM bookmarks;",
            )
            .unwrap();

        let ids: Vec<i32> = repo
            .get_history(None, Some(&Tag::new("_mem_")?), 10)?
            .iter()
            .map(|entry| entry.bookmark_id)
            .collect();

        assert_eq!(ids, vec![2, 1]);
        Ok(())
    }

    #[test]
    fn given_bookmarks_with_history_when_counting_then_only_entries_of_that_id_count(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let repo = SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?;
        let mut counted = create_test_bookmark("A", "a one", vec!["_snip_"])?;
        let mut other = create_test_bookmark("B", "b one", vec!["_snip_"])?;
        repo.add(&mut counted)?;
        repo.add(&mut other)?;
        counted.url = "a two".to_string();
        repo.update(&counted)?;
        other.url = "b two".to_string();
        repo.update(&other)?;
        repo.delete(counted.id.unwrap())?;

        assert_eq!(repo.count_history(counted.id.unwrap())?, 2);
        assert_eq!(repo.count_history(99999)?, 0);
        Ok(())
    }

    #[test]
    fn given_memory_when_system_tag_is_removed_then_the_old_state_is_kept(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let repo = SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?;
        let mut memory = create_test_bookmark("Port", "Runs on 5432", vec!["_mem_"])?;
        repo.add(&mut memory)?;

        memory.tags = HashSet::from([Tag::new("plain")?]);
        repo.update(&memory)?;

        let history = repo.get_history(memory.id, None, 10)?;
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].tags, ",_mem_,");
        Ok(())
    }

    #[test]
    fn given_old_text_in_history_when_searching_then_only_current_text_is_found(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let repo = SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?;
        let mut memory = create_test_bookmark("Port", "zqoldtoken value", vec!["_mem_"])?;
        repo.add(&mut memory)?;

        memory.url = "zqnewtoken value".to_string();
        repo.update(&memory)?;

        assert!(repo
            .get_bookmarks_fts_ranked("zqoldtoken", None)?
            .is_empty());
        assert_eq!(repo.get_bookmarks_fts_ranked("zqnewtoken", None)?.len(), 1);
        Ok(())
    }

    #[test]
    fn given_two_bookmarks_when_one_is_purged_then_the_other_keeps_its_history(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let repo = SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?;
        let mut purged = create_test_bookmark("A", "a one", vec!["_mem_"])?;
        let mut kept = create_test_bookmark("B", "b one", vec!["_mem_"])?;
        repo.add(&mut purged)?;
        repo.add(&mut kept)?;
        purged.url = "a two".to_string();
        kept.url = "b two".to_string();
        repo.update(&purged)?;
        repo.update(&kept)?;

        assert!(repo.purge(purged.id.unwrap())?);

        assert!(repo.get_by_id(purged.id.unwrap())?.is_none());
        assert!(repo.get_history(purged.id, None, 10)?.is_empty());
        assert_eq!(repo.get_history(kept.id, None, 10)?.len(), 1);
        assert!(repo.get_by_id(kept.id.unwrap())?.is_some());
        Ok(())
    }

    /// True if the text occurs in the database file or its write-ahead log.
    fn database_files_contain(db_path: &std::path::Path, text: &str) -> bool {
        let wal = db_path.with_extension("db-wal");
        [db_path, wal.as_path()].iter().any(|path| {
            std::fs::read(path)
                .map(|bytes| bytes.windows(text.len()).any(|w| w == text.as_bytes()))
                .unwrap_or(false)
        })
    }

    #[test]
    fn given_secret_in_old_and_deleted_versions_when_purged_and_scrubbed_then_it_is_gone_from_the_database_files(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let repo = SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?;
        // These tokens have no stem to lose, so the index stores them as written
        let mut memory =
            create_test_bookmark("Credentials", "token qrlfqmrhlgggddx", vec!["_mem_"])?;
        repo.add(&mut memory)?;
        let id = memory.id.unwrap();
        // Leaves the old text in history, in freed pages and in the full-text index
        memory.url = "token wvbkzjxqpntgdd".to_string();
        repo.update(&memory)?;
        // Leaves the current text in a history entry of change 'delete'
        repo.delete(id)?;
        assert!(database_files_contain(&db_path, "qrlfqmrhlgggddx"));
        assert!(database_files_contain(&db_path, "wvbkzjxqpntgdd"));

        repo.purge(id)?;
        repo.scrub()?;

        assert!(!database_files_contain(&db_path, "qrlfqmrhlgggddx"));
        assert!(!database_files_contain(&db_path, "wvbkzjxqpntgdd"));
        Ok(())
    }

    #[test]
    fn given_scrubbed_index_when_bookmark_is_deleted_then_searching_its_id_does_not_fail(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let repo = SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?;
        let mut kept = create_test_bookmark("Kept", "stays", vec!["plain"])?;
        repo.add(&mut kept)?;
        let mut deleted = create_test_bookmark("Gone", "goes", vec!["plain"])?;
        repo.add(&mut deleted)?;
        let deleted_id = deleted.id.unwrap();

        repo.scrub()?;
        repo.delete(deleted_id)?;

        let hits = repo
            .get_bookmarks_fts(&deleted_id.to_string())
            .expect("searching a deleted ID must not fail");
        assert!(hits.is_empty());
        // Rank 1 also compares the index with the rows
        rusqlite::Connection::open(&db_path)
            .unwrap()
            .execute_batch(
                "INSERT INTO bookmarks_fts(bookmarks_fts, rank) VALUES('integrity-check', 1)",
            )
            .expect("index must match the rows");
        Ok(())
    }

    #[test]
    fn given_index_with_several_segments_when_scrubbed_then_no_delete_key_keeps_the_secret(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let repo = SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?;
        let words = |prefix: &str, count: usize| -> String {
            (0..count)
                .map(|i| format!("{prefix}{i}"))
                .collect::<Vec<_>>()
                .join(" ")
        };
        for index in 0..3 {
            let mut filler = create_test_bookmark(
                "Filler",
                &words(&format!("filler{index}word"), 150),
                vec!["_mem_"],
            )?;
            repo.add(&mut filler)?;
        }
        for index in 0..2 {
            let mut small =
                create_test_bookmark("Small", &format!("small memory {index}"), vec!["_mem_"])?;
            repo.add(&mut small)?;
            repo.purge(small.id.unwrap())?;
            repo.scrub()?;
        }
        let mut large = create_test_bookmark("Large", &words("largeword", 1500), vec!["_mem_"])?;
        repo.add(&mut large)?;
        let mut secret = create_test_bookmark("Secret", "token qrlfqmrhlgggddx", vec!["_mem_"])?;
        repo.add(&mut secret)?;

        repo.purge(secret.id.unwrap())?;
        repo.scrub()?;

        assert!(!database_files_contain(&db_path, "qrlfqmrhlgggddx"));
        Ok(())
    }

    #[test]
    fn given_other_connection_reading_when_scrubbed_then_fails_and_succeeds_once_it_is_closed(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let repo = SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?;
        let mut memory =
            create_test_bookmark("Credentials", "token qrlfqmrhlgggddx", vec!["_mem_"])?;
        repo.add(&mut memory)?;
        let reader = rusqlite::Connection::open(&db_path).unwrap();
        reader.execute_batch("BEGIN").unwrap();
        let _: i64 = reader
            .query_row("SELECT count(*) FROM bookmarks", [], |r| r.get(0))
            .unwrap();

        repo.purge(memory.id.unwrap())?;
        assert!(repo.scrub().is_err());

        reader.execute_batch("COMMIT").unwrap();
        drop(reader);
        repo.scrub()?;
        assert!(!database_files_contain(&db_path, "qrlfqmrhlgggddx"));
        Ok(())
    }

    #[test]
    fn given_deleted_bookmark_when_reinserted_then_it_returns_under_its_old_id_and_is_searchable(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let repo = SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?;
        let mut first = create_test_bookmark("First", "zqfirst value", vec!["_mem_"])?;
        let mut second = create_test_bookmark("Second", "zqsecond value", vec!["_mem_"])?;
        repo.add(&mut first)?;
        repo.add(&mut second)?;
        let id = first.id.unwrap();
        repo.delete(id)?;

        repo.reinsert(&first)?;

        assert_eq!(repo.get_by_id(id)?.unwrap().url, "zqfirst value");
        assert_eq!(repo.get_bookmarks_fts_ranked("zqfirst", None)?.len(), 1);
        Ok(())
    }

    #[test]
    fn given_purged_bookmark_when_searching_others_then_search_still_works(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let repo = SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?;
        let mut purged = create_test_bookmark("A", "zqpurged value", vec!["_mem_"])?;
        let mut kept = create_test_bookmark("B", "zqkept value", vec!["_mem_"])?;
        repo.add(&mut purged)?;
        repo.add(&mut kept)?;

        repo.purge(purged.id.unwrap())?;

        assert!(repo.get_bookmarks_fts_ranked("zqpurged", None)?.is_empty());
        assert_eq!(repo.get_bookmarks_fts_ranked("zqkept", None)?.len(), 1);
        Ok(())
    }

    #[test]
    fn given_unknown_id_when_purged_then_nothing_is_removed() -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let repo = SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?;

        assert!(!repo.purge(99999)?);
        Ok(())
    }

    #[test]
    fn given_other_writer_active_when_update_on_fresh_connection_then_waits_and_succeeds(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let db_path = db_path.to_str().unwrap();
        let mut bookmark = create_test_bookmark("Port", "Runs on 5432", vec!["_mem_"])?;
        SqliteBookmarkRepository::from_url(db_path)?.add(&mut bookmark)?;
        let repo = SqliteBookmarkRepository::from_url(db_path)?;
        bookmark.url = "Runs on 5433".to_string();

        let holder = hold_write_lock_briefly(db_path);
        let result = repo.update(&bookmark);
        holder.join().unwrap();

        result?;
        assert_eq!(repo.get_history(bookmark.id, None, 10)?.len(), 1);
        Ok(())
    }

    /// Holds the database write lock from a second connection for a moment, as another bkmr
    /// process would. Returns once the lock is taken.
    fn hold_write_lock_briefly(db_path: &str) -> std::thread::JoinHandle<()> {
        let db_path = db_path.to_string();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let other_process = rusqlite::Connection::open(db_path).unwrap();
            other_process.execute_batch("BEGIN IMMEDIATE").unwrap();
            locked_tx.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(300));
            other_process.execute_batch("COMMIT").unwrap();
        });
        locked_rx.recv().unwrap();
        holder
    }

    #[test]
    fn given_other_writer_active_when_add_on_fresh_connection_then_waits_and_succeeds(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let db_path = db_path.to_str().unwrap();
        // Migrations run on the first pool and connect the FTS5 vtab there. The second pool has
        // fresh connections, as in each CLI run, with the vtab behind the insert trigger not yet
        // connected, which is what used to defeat busy_timeout.
        drop(SqliteBookmarkRepository::from_url(db_path)?);
        let repo = SqliteBookmarkRepository::from_url(db_path)?;
        let mut bookmark = create_test_bookmark("Added", "https://example.com/add", vec!["test"])?;

        let holder = hold_write_lock_briefly(db_path);
        let result = repo.add(&mut bookmark);
        holder.join().unwrap();

        result?;
        assert!(repo.get_by_url("https://example.com/add")?.is_some());
        Ok(())
    }

    #[test]
    fn given_other_writer_active_when_delete_on_fresh_connection_then_waits_and_succeeds(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let db_path = db_path.to_str().unwrap();
        let mut bookmark =
            create_test_bookmark("Deleted", "https://example.com/delete", vec!["test"])?;
        SqliteBookmarkRepository::from_url(db_path)?.add(&mut bookmark)?;
        let id = bookmark.id.unwrap();
        let repo = SqliteBookmarkRepository::from_url(db_path)?;

        let holder = hold_write_lock_briefly(db_path);
        let result = repo.delete(id);
        holder.join().unwrap();

        assert!(result?);
        assert!(repo.get_by_id(id)?.is_none());
        Ok(())
    }

    // Collection of unreferenced blobs: one test per row of the lifecycle table in
    // thoughts/designs/2026-12-12-image-blobs.md, plus orphans and the bytes in the file.

    /// The marker makes the bytes findable in the database files
    const COLLECT_IMAGE: &[u8] = b"RIFF\x24\0\0\0WEBPVP8L blobmarkerqzxjvkwpqh";
    const COLLECT_MARKER: &str = "blobmarkerqzxjvkwpqh";

    fn collect_repo(
        dir: &tempfile::TempDir,
        markdown_keep: u32,
    ) -> Result<SqliteBookmarkRepository, DomainError> {
        let db_path = dir.path().join("bkmr.db");
        Ok(
            SqliteBookmarkRepository::from_url(db_path.to_str().unwrap())?.with_history_retention(
                HistoryRetention {
                    markdown: markdown_keep,
                    ..HistoryRetention::default()
                },
            ),
        )
    }

    fn image_note(
        repo: &SqliteBookmarkRepository,
        sha: &str,
        title: &str,
    ) -> Result<Bookmark, DomainError> {
        // The title in the content too: two notes cannot have the same content (URL is unique)
        let content = format!("{title}\n![s](bkmr-blob:{sha})");
        let mut note = create_test_bookmark(title, &content, vec!["_md_"])?;
        repo.add(&mut note)?;
        Ok(note)
    }

    fn is_stored(repo: &SqliteBookmarkRepository, sha: &str) -> bool {
        use crate::domain::repositories::blob_repository::BlobRepository;
        repo.get(sha).unwrap().is_some()
    }

    fn put_image(repo: &SqliteBookmarkRepository) -> String {
        use crate::domain::repositories::blob_repository::BlobRepository;
        repo.put(COLLECT_IMAGE, "image/webp").unwrap()
    }

    #[test]
    fn given_deleted_note_with_saved_state_when_collecting_then_keeps_its_blob(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let repo = collect_repo(&dir, 10)?;
        let sha = put_image(&repo);
        let note = image_note(&repo, &sha, "note")?;

        repo.delete(note.id.unwrap())?;

        assert!(is_stored(&repo, &sha), "the delete can still be undone");
        Ok(())
    }

    #[test]
    fn given_no_saved_states_when_note_deleted_then_collects_its_blob() -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let repo = collect_repo(&dir, 0)?;
        let sha = put_image(&repo);
        let note = image_note(&repo, &sha, "note")?;

        repo.delete(note.id.unwrap())?;

        assert!(!is_stored(&repo, &sha));
        Ok(())
    }

    #[test]
    fn given_edit_removing_image_with_saved_state_when_collecting_then_keeps_its_blob(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let repo = collect_repo(&dir, 10)?;
        let sha = put_image(&repo);
        let mut note = image_note(&repo, &sha, "note")?;

        note.url = "no image any more".to_string();
        repo.update(&note)?;

        assert!(is_stored(&repo, &sha), "the edit can still be undone");
        Ok(())
    }

    #[test]
    fn given_no_saved_states_when_edit_removes_image_then_collects_its_blob(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let repo = collect_repo(&dir, 0)?;
        let sha = put_image(&repo);
        let mut note = image_note(&repo, &sha, "note")?;

        note.url = "no image any more".to_string();
        repo.update(&note)?;

        assert!(!is_stored(&repo, &sha));
        Ok(())
    }

    #[test]
    fn given_history_trimmed_past_last_reference_when_updating_then_collects_its_blob(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let repo = collect_repo(&dir, 1)?;
        let sha = put_image(&repo);
        let mut note = image_note(&repo, &sha, "note")?;
        note.url = "no image any more".to_string();
        repo.update(&note)?;
        assert!(
            is_stored(&repo, &sha),
            "the one saved state still has the image"
        );

        note.url = "still no image".to_string();
        repo.update(&note)?;

        assert!(!is_stored(&repo, &sha));
        Ok(())
    }

    #[test]
    fn given_lowered_retention_when_trimming_all_history_then_collects_the_blob(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let repo = collect_repo(&dir, 10)?;
        let sha = put_image(&repo);
        let note = image_note(&repo, &sha, "note")?;
        repo.delete(note.id.unwrap())?;
        assert!(is_stored(&repo, &sha));
        drop(repo);

        let lowered = collect_repo(&dir, 0)?;
        lowered.trim_all_history()?;

        assert!(!is_stored(&lowered, &sha));
        Ok(())
    }

    #[test]
    fn given_blob_shared_by_two_notes_when_one_is_purged_then_keeps_it() -> Result<(), DomainError>
    {
        let dir = tempfile::tempdir().unwrap();
        let repo = collect_repo(&dir, 10)?;
        let sha = put_image(&repo);
        let first = image_note(&repo, &sha, "first")?;
        image_note(&repo, &sha, "second")?;

        repo.purge(first.id.unwrap())?;

        assert!(is_stored(&repo, &sha));
        Ok(())
    }

    fn age_blob(repo: &SqliteBookmarkRepository, sha: &str) {
        let mut conn = repo.get_connection().unwrap();
        sql_query("UPDATE blobs SET created_at = datetime('now', '-2 days') WHERE sha256 = ?1")
            .bind::<Text, _>(sha)
            .execute(&mut conn)
            .unwrap();
    }

    #[test]
    fn given_day_old_blob_no_note_references_when_another_bookmark_is_deleted_then_collects_it(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let repo = collect_repo(&dir, 10)?;
        // A put whose add failed or never happened, two days ago
        let sha = put_image(&repo);
        age_blob(&repo, &sha);
        let mut other = create_test_bookmark("other", "https://example.com", vec!["plain"])?;
        repo.add(&mut other)?;

        repo.delete(other.id.unwrap())?;

        assert!(!is_stored(&repo, &sha));
        Ok(())
    }

    #[test]
    fn given_fresh_blob_no_note_references_yet_when_another_bookmark_is_deleted_then_keeps_it(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let repo = collect_repo(&dir, 10)?;
        // `bkmr blob put` done, the note that will show it not yet written
        let sha = put_image(&repo);
        let mut other = create_test_bookmark("other", "https://example.com", vec!["plain"])?;
        repo.add(&mut other)?;

        repo.delete(other.id.unwrap())?;

        assert!(is_stored(&repo, &sha), "the pending add can still use it");
        Ok(())
    }

    #[test]
    fn given_fresh_blob_no_note_references_yet_when_an_update_trims_history_then_keeps_it(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let repo = collect_repo(&dir, 0)?;
        let mut other = create_test_bookmark("other", "first text", vec!["_md_"])?;
        repo.add(&mut other)?;
        let sha = put_image(&repo);

        // Retention 0: the update saves a state and trims it at once
        other.url = "second text".to_string();
        repo.update(&other)?;

        assert!(is_stored(&repo, &sha), "the pending add can still use it");
        Ok(())
    }

    #[test]
    fn given_fresh_blob_no_note_references_yet_when_another_note_is_purged_then_keeps_it(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        use crate::domain::repositories::blob_repository::BlobRepository;
        let repo = collect_repo(&dir, 10)?;
        let pending = repo
            .put(b"RIFF\x24\0\0\0WEBPVP8L pending image", "image/webp")
            .unwrap();
        let purged_sha = put_image(&repo);
        let note = image_note(&repo, &purged_sha, "note")?;

        repo.purge(note.id.unwrap())?;

        assert!(
            !is_stored(&repo, &purged_sha),
            "the purged note's image goes"
        );
        assert!(
            is_stored(&repo, &pending),
            "the pending add can still use it"
        );
        Ok(())
    }

    #[test]
    fn given_purged_note_when_scrubbed_then_its_image_bytes_are_gone_from_the_database_files(
    ) -> Result<(), DomainError> {
        let dir = tempfile::tempdir().unwrap();
        let repo = collect_repo(&dir, 10)?;
        let db_path = dir.path().join("bkmr.db");
        let sha = put_image(&repo);
        let note = image_note(&repo, &sha, "note")?;
        assert!(database_files_contain(&db_path, COLLECT_MARKER));

        repo.purge(note.id.unwrap())?;
        repo.scrub()?;

        assert!(!is_stored(&repo, &sha));
        assert!(!database_files_contain(&db_path, COLLECT_MARKER));
        Ok(())
    }
}
