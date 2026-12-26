// bkmr/src/infrastructure/repositories/sqlite/blob_repository.rs
//! The `blobs` table. The same struct as the bookmark repository, so that reference checks and
//! collection can run inside the transactions that write bookmarks and history.

use crate::domain::blob::{blob_refs, sha256_hex, Blob, BlobInfo, BlobStats, MimeCount};
use crate::domain::error::DomainResult;
use crate::domain::repositories::blob_repository::BlobRepository;
use crate::infrastructure::repositories::sqlite::error::{SqliteRepositoryError, SqliteResult};
use crate::infrastructure::repositories::sqlite::repository::SqliteBookmarkRepository;
use crate::infrastructure::repositories::sqlite::schema::blobs;
use diesel::prelude::*;
use diesel::SqliteConnection;
use std::collections::HashSet;

/// The shas among `shas` that are not stored, in the given order
fn missing_in(conn: &mut SqliteConnection, shas: &[String]) -> QueryResult<Vec<String>> {
    if shas.is_empty() {
        return Ok(Vec::new());
    }
    let stored: HashSet<String> = blobs::table
        .filter(blobs::sha256.eq_any(shas))
        .select(blobs::sha256)
        .load(conn)?
        .into_iter()
        .collect();
    Ok(shas
        .iter()
        .filter(|sha| !stored.contains(*sha))
        .cloned()
        .collect())
}

/// Fail when `content` references a blob that is not stored. Called inside the transaction that
/// writes the content, so a collection cannot remove a blob between this check and the write.
pub(super) fn check_references(conn: &mut SqliteConnection, content: &str) -> SqliteResult<()> {
    let missing = missing_in(conn, &blob_refs(content))?;
    if missing.is_empty() {
        Ok(())
    } else {
        Err(SqliteRepositoryError::MissingBlobs(missing))
    }
}

/// How long a blob no row has referenced yet survives collection: the time between
/// `bkmr blob put` and the add or edit that uses it. An SQLite datetime modifier.
const UNUSED_GRACE: &str = "-1 day";

/// Delete the blobs that no bookmark and no saved history state references any more. Called once
/// at the end of each write transaction that removed a bookmark or a saved state, with the content
/// of the removed rows, so undo keeps its images and a purge takes them along at once.
///
/// A blob the removed rows did not reference goes only after `UNUSED_GRACE`: one just stored with
/// `bkmr blob put` is referenced by no row until its note is written, and an unrelated delete or
/// history trim in between must not take it. This also removes, later, blobs whose note was never
/// written (a put whose add failed).
///
/// ponytail: scans the text of every bookmark and saved state per blob, O(blobs × rows); fine for
/// thousands of rows. Upgrade path: a reference table maintained on write.
pub(super) fn collect_unreferenced(
    conn: &mut SqliteConnection,
    removed_content: &[String],
) -> QueryResult<usize> {
    let mut released: Vec<String> = Vec::new();
    for sha in removed_content.iter().flat_map(|text| blob_refs(text)) {
        if !released.contains(&sha) {
            released.push(sha);
        }
    }
    let released = serde_json::to_string(&released).expect("a list of strings serializes");
    // instr, not LIKE: a reference is a plain substring, and the full sha cannot match another one.
    // created_at is CURRENT_TIMESTAMP text, in the same form datetime() returns.
    diesel::sql_query(
        "DELETE FROM blobs
         WHERE NOT EXISTS (SELECT 1 FROM bookmarks WHERE instr(URL, blobs.sha256) > 0)
           AND NOT EXISTS (SELECT 1 FROM bookmark_history WHERE instr(URL, blobs.sha256) > 0)
           AND (sha256 IN (SELECT value FROM json_each(?1))
                OR created_at <= datetime('now', ?2))",
    )
    .bind::<diesel::sql_types::Text, _>(released)
    .bind::<diesel::sql_types::Text, _>(UNUSED_GRACE)
    .execute(conn)
}

#[derive(QueryableByName)]
struct InfoRow {
    #[diesel(sql_type = diesel::sql_types::Text)]
    sha256: String,
    #[diesel(sql_type = diesel::sql_types::Text)]
    mime: String,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    size: i64,
    #[diesel(sql_type = diesel::sql_types::Timestamp)]
    created_at: chrono::NaiveDateTime,
}

#[derive(QueryableByName)]
struct MimeRow {
    #[diesel(sql_type = diesel::sql_types::Text)]
    mime: String,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    count: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    bytes: i64,
}

#[derive(QueryableByName)]
struct ReferenceCounts {
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    in_bookmarks: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    only_in_history: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    unreferenced: i64,
}

impl SqliteBookmarkRepository {
    /// Stored images by type and by what keeps them, for `bkmr info`. A reference is found the
    /// way `collect_unreferenced` finds it, so the counts say what collection would keep.
    ///
    /// ponytail: the same O(blobs × rows) text scan as collection.
    pub fn blob_stats(&self) -> DomainResult<BlobStats> {
        let mut conn = self.get_connection()?;

        let per_mime = diesel::sql_query(
            "SELECT mime, COUNT(*) AS count, SUM(length(data)) AS bytes
             FROM blobs GROUP BY mime ORDER BY count DESC, mime",
        )
        .load::<MimeRow>(&mut conn)
        .map_err(SqliteRepositoryError::DatabaseError)?
        .into_iter()
        .map(|row| MimeCount {
            mime: row.mime,
            count: row.count as usize,
            bytes: row.bytes as u64,
        })
        .collect();

        // TOTAL, not SUM: it gives 0 rather than NULL for an empty table
        let refs = diesel::sql_query(
            "SELECT CAST(TOTAL(in_bookmarks) AS INTEGER) AS in_bookmarks,
                    CAST(TOTAL(NOT in_bookmarks AND in_history) AS INTEGER) AS only_in_history,
                    CAST(TOTAL(NOT in_bookmarks AND NOT in_history) AS INTEGER) AS unreferenced
             FROM (SELECT EXISTS (SELECT 1 FROM bookmarks
                                  WHERE instr(URL, blobs.sha256) > 0) AS in_bookmarks,
                          EXISTS (SELECT 1 FROM bookmark_history
                                  WHERE instr(URL, blobs.sha256) > 0) AS in_history
                   FROM blobs)",
        )
        .get_result::<ReferenceCounts>(&mut conn)
        .map_err(SqliteRepositoryError::DatabaseError)?;

        Ok(BlobStats {
            per_mime,
            in_bookmarks: refs.in_bookmarks as usize,
            only_in_history: refs.only_in_history as usize,
            unreferenced: refs.unreferenced as usize,
        })
    }
}

impl BlobRepository for SqliteBookmarkRepository {
    fn put(&self, data: &[u8], mime: &str) -> DomainResult<String> {
        let sha = sha256_hex(data);
        let mut conn = self.get_connection()?;
        // Same bytes, same key: a second put changes nothing, created_at included
        diesel::insert_into(blobs::table)
            .values((
                blobs::sha256.eq(&sha),
                blobs::mime.eq(mime),
                blobs::data.eq(data),
            ))
            .on_conflict(blobs::sha256)
            .do_nothing()
            .execute(&mut conn)
            .map_err(SqliteRepositoryError::DatabaseError)?;
        Ok(sha)
    }

    fn get(&self, sha: &str) -> DomainResult<Option<Blob>> {
        let mut conn = self.get_connection()?;
        let row = blobs::table
            .find(sha)
            .select((blobs::mime, blobs::data))
            .first::<(String, Vec<u8>)>(&mut conn)
            .optional()
            .map_err(SqliteRepositoryError::DatabaseError)?;
        Ok(row.map(|(mime, data)| Blob {
            sha256: sha.to_string(),
            mime,
            data,
        }))
    }

    fn list(&self) -> DomainResult<Vec<BlobInfo>> {
        let mut conn = self.get_connection()?;
        // sha256 makes the order of equally large images stable
        let rows = diesel::sql_query(
            "SELECT sha256, mime, length(data) AS size, created_at
             FROM blobs ORDER BY size DESC, sha256",
        )
        .load::<InfoRow>(&mut conn)
        .map_err(SqliteRepositoryError::DatabaseError)?;
        Ok(rows
            .into_iter()
            .map(|row| BlobInfo {
                sha256: row.sha256,
                mime: row.mime,
                size: row.size as u64,
                created_at: row.created_at.and_utc(),
            })
            .collect())
    }

    fn missing(&self, shas: &[String]) -> DomainResult<Vec<String>> {
        let mut conn = self.get_connection()?;
        Ok(missing_in(&mut conn, shas).map_err(SqliteRepositoryError::DatabaseError)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::bookmark::Bookmark;
    use crate::domain::error::DomainError;
    use crate::domain::repositories::repository::BookmarkRepository;
    use crate::domain::tag::Tag;
    use crate::util::testing::setup_test_db;
    use diesel::sql_types::{Integer, Text};
    use std::collections::HashSet;

    const WEBP: &[u8] = b"RIFF\x24\0\0\0WEBPVP8L test image";

    #[derive(QueryableByName)]
    struct Count {
        #[diesel(sql_type = Integer)]
        n: i32,
    }

    #[derive(QueryableByName)]
    struct CreatedAt {
        #[diesel(sql_type = Text)]
        created_at: String,
    }

    fn count_blobs(repo: &SqliteBookmarkRepository) -> i32 {
        let mut conn = repo.get_connection().unwrap();
        diesel::sql_query("SELECT count(*) AS n FROM blobs")
            .get_result::<Count>(&mut conn)
            .unwrap()
            .n
    }

    fn created_at(repo: &SqliteBookmarkRepository, sha: &str) -> String {
        let mut conn = repo.get_connection().unwrap();
        diesel::sql_query("SELECT created_at FROM blobs WHERE sha256 = ?1")
            .bind::<Text, _>(sha)
            .get_result::<CreatedAt>(&mut conn)
            .unwrap()
            .created_at
    }

    #[test]
    fn given_bytes_when_put_then_returns_their_sha_and_get_returns_them() -> DomainResult<()> {
        let repo = setup_test_db();

        let sha = repo.put(WEBP, "image/webp")?;

        assert_eq!(sha, sha256_hex(WEBP));
        assert_eq!(
            repo.get(&sha)?,
            Some(Blob {
                sha256: sha.clone(),
                mime: "image/webp".to_string(),
                data: WEBP.to_vec(),
            })
        );
        Ok(())
    }

    #[test]
    fn given_stored_bytes_when_put_again_then_keeps_one_row_and_its_created_at() -> DomainResult<()>
    {
        let repo = setup_test_db();
        let sha = repo.put(WEBP, "image/webp")?;
        // An old stamp, so a rewrite by the second put would show
        let mut conn = repo.get_connection().unwrap();
        diesel::sql_query("UPDATE blobs SET created_at = '2020-01-01 00:00:00'")
            .execute(&mut conn)
            .unwrap();
        drop(conn);

        let again = repo.put(WEBP, "image/webp")?;

        assert_eq!(again, sha);
        assert_eq!(count_blobs(&repo), 1);
        assert_eq!(created_at(&repo, &sha), "2020-01-01 00:00:00");
        Ok(())
    }

    #[test]
    fn given_new_blob_when_put_then_stamps_created_at() -> DomainResult<()> {
        let repo = setup_test_db();

        let sha = repo.put(WEBP, "image/webp")?;

        assert!(
            created_at(&repo, &sha).starts_with("20"),
            "created_at is set on insert"
        );
        Ok(())
    }

    #[test]
    fn given_unknown_sha_when_get_then_returns_none() -> DomainResult<()> {
        let repo = setup_test_db();

        assert_eq!(repo.get(&sha256_hex(b"never stored"))?, None);
        Ok(())
    }

    #[test]
    fn given_known_and_unknown_shas_when_missing_then_returns_the_unknown_in_order(
    ) -> DomainResult<()> {
        let repo = setup_test_db();
        let stored = repo.put(WEBP, "image/webp")?;
        let unknown_a = sha256_hex(b"a");
        let unknown_b = sha256_hex(b"b");

        let missing = repo.missing(&[unknown_b.clone(), stored, unknown_a.clone()])?;

        assert_eq!(missing, vec![unknown_b, unknown_a]);
        assert!(repo.missing(&[])?.is_empty());
        Ok(())
    }

    fn note(content: &str) -> Bookmark {
        let tags: HashSet<Tag> = [Tag::new("_md_").unwrap()].into_iter().collect();
        Bookmark::new(content, "image note", "", tags).unwrap()
    }

    fn count_bookmarks(repo: &SqliteBookmarkRepository) -> i32 {
        let mut conn = repo.get_connection().unwrap();
        diesel::sql_query("SELECT count(*) AS n FROM bookmarks")
            .get_result::<Count>(&mut conn)
            .unwrap()
            .n
    }

    fn assert_names_only(err: DomainError, missing: &str, stored: &str) {
        assert!(
            matches!(err, DomainError::MissingBlobs(ref shas) if shas == &vec![missing.to_string()]),
            "expected MissingBlobs([{missing}]), got {err:?}"
        );
        assert!(
            !err.to_string().contains(stored),
            "names only the missing sha: {err}"
        );
        assert!(
            err.to_string().contains(missing),
            "names the missing sha: {err}"
        );
    }

    #[test]
    fn given_content_with_unknown_reference_when_add_then_fails_naming_it_and_writes_nothing() {
        let repo = setup_test_db();
        let stored = repo.put(WEBP, "image/webp").unwrap();
        let unknown = sha256_hex(b"never stored");
        let before = count_bookmarks(&repo);
        let mut bookmark = note(&format!(
            "![a](bkmr-blob:{stored})\n![b](bkmr-blob:{unknown})"
        ));

        let err = repo.add(&mut bookmark).unwrap_err();

        assert_names_only(err, &unknown, &stored);
        assert_eq!(count_bookmarks(&repo), before);
        assert_eq!(bookmark.id, None);
    }

    #[test]
    fn given_content_with_known_references_when_add_then_stores_it() -> DomainResult<()> {
        let repo = setup_test_db();
        let stored = repo.put(WEBP, "image/webp")?;
        let mut bookmark = note(&format!("![a](bkmr-blob:{stored})"));

        repo.add(&mut bookmark)?;

        assert!(bookmark.id.is_some());
        Ok(())
    }

    #[test]
    fn given_new_content_with_unknown_reference_when_update_then_fails_and_keeps_old_content(
    ) -> DomainResult<()> {
        let repo = setup_test_db();
        let stored = repo.put(WEBP, "image/webp")?;
        let unknown = sha256_hex(b"never stored");
        let old_content = format!("![a](bkmr-blob:{stored})");
        let mut bookmark = note(&old_content);
        repo.add(&mut bookmark)?;

        bookmark.url = format!("{old_content}\n![b](bkmr-blob:{unknown})");
        let err = repo.update(&bookmark).unwrap_err();

        assert_names_only(err, &unknown, &stored);
        let kept = repo.get_by_id(bookmark.id.unwrap())?.unwrap();
        assert_eq!(kept.url, old_content);
        Ok(())
    }

    #[test]
    fn given_deleted_note_with_unknown_reference_when_reinsert_then_fails_and_stays_deleted(
    ) -> DomainResult<()> {
        let repo = setup_test_db();
        let mut bookmark = note("plain text first");
        repo.add(&mut bookmark)?;
        let id = bookmark.id.unwrap();
        repo.delete(id)?;
        let unknown = sha256_hex(b"never stored");
        bookmark.url = format!("![b](bkmr-blob:{unknown})");

        let err = repo.reinsert(&bookmark).unwrap_err();

        assert!(
            matches!(err, DomainError::MissingBlobs(ref shas) if shas == &vec![unknown.clone()]),
            "got {err:?}"
        );
        assert!(repo.get_by_id(id)?.is_none());
        Ok(())
    }

    #[test]
    fn given_no_images_when_blob_stats_then_everything_is_zero() -> DomainResult<()> {
        let repo = setup_test_db();

        assert_eq!(repo.blob_stats()?, BlobStats::default());
        Ok(())
    }

    #[test]
    fn given_images_of_two_types_when_blob_stats_then_counts_and_sizes_them_per_type(
    ) -> DomainResult<()> {
        let repo = setup_test_db();
        let webp_a = b"RIFF\x24\0\0\0WEBPVP8L a".to_vec();
        let webp_b = b"RIFF\x24\0\0\0WEBPVP8L bb".to_vec();
        let png = b"\x89PNG\r\n\x1a\n png".to_vec();
        for (data, mime) in [
            (&webp_a, "image/webp"),
            (&webp_b, "image/webp"),
            (&png, "image/png"),
        ] {
            repo.put(data, mime)?;
        }

        let stats = repo.blob_stats()?;

        assert_eq!(
            stats.per_mime,
            vec![
                MimeCount {
                    mime: "image/webp".to_string(),
                    count: 2,
                    bytes: (webp_a.len() + webp_b.len()) as u64,
                },
                MimeCount {
                    mime: "image/png".to_string(),
                    count: 1,
                    bytes: png.len() as u64,
                },
            ],
            "most frequent type first"
        );
        Ok(())
    }

    #[test]
    fn given_images_kept_by_a_note_by_history_and_by_nothing_when_blob_stats_then_tells_them_apart(
    ) -> DomainResult<()> {
        let repo = setup_test_db();
        let in_note = repo.put(b"RIFF\x24\0\0\0WEBPVP8L in note", "image/webp")?;
        let in_history = repo.put(b"RIFF\x24\0\0\0WEBPVP8L in history", "image/webp")?;
        repo.put(b"RIFF\x24\0\0\0WEBPVP8L put only", "image/webp")?;
        let mut kept = note(&format!("![a](bkmr-blob:{in_note})"));
        repo.add(&mut kept)?;
        // The edit drops the image from the note, its saved state still has it
        let mut edited = note(&format!("![b](bkmr-blob:{in_history})"));
        repo.add(&mut edited)?;
        edited.url = "image removed".to_string();
        repo.update(&edited)?;

        let stats = repo.blob_stats()?;

        assert_eq!(
            (
                stats.in_bookmarks,
                stats.only_in_history,
                stats.unreferenced
            ),
            (1, 1, 1)
        );
        Ok(())
    }

    #[test]
    fn given_image_in_a_note_and_its_history_when_blob_stats_then_counts_it_as_in_bookmarks(
    ) -> DomainResult<()> {
        let repo = setup_test_db();
        let sha = repo.put(WEBP, "image/webp")?;
        let mut bookmark = note(&format!("![a](bkmr-blob:{sha})"));
        repo.add(&mut bookmark)?;
        bookmark.url = format!("{}\nmore text", bookmark.url);
        repo.update(&bookmark)?;

        let stats = repo.blob_stats()?;

        assert_eq!(
            (
                stats.in_bookmarks,
                stats.only_in_history,
                stats.unreferenced
            ),
            (1, 0, 0)
        );
        Ok(())
    }
}
