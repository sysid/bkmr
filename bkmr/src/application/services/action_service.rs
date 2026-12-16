// src/application/services/action_service.rs
use crate::domain::action::ExecOptions;
use crate::domain::action_resolver::ActionResolver;
use crate::domain::bookmark::Bookmark;
use crate::domain::error::DomainResult;
use crate::domain::repositories::repository::BookmarkRepository;
use crate::util::validation::ValidationHelper;
use std::sync::Arc;
use tracing::{debug, instrument, warn};

/// Service for executing actions on bookmarks
pub trait ActionService: Send + Sync {
    /// Executes the default action for a bookmark
    fn execute_default_action(&self, bookmark: &Bookmark) -> DomainResult<()>;

    /// Executes the default action for a bookmark by ID
    fn execute_default_action_by_id(&self, id: i32) -> DomainResult<()>;

    /// Executes the default action for a bookmark with override for interactive mode
    fn execute_default_action_with_options(
        &self,
        bookmark: &Bookmark,
        no_edit: bool,
        script_args: &[String],
    ) -> DomainResult<()>;

    /// Gets a description of the default action for a bookmark
    fn get_default_action_description(&self, bookmark: &Bookmark) -> &'static str;

    /// Counts an attempt to deliver this bookmark's content. A failed write only warns:
    /// losing a count must not block the content the user asked for.
    fn record_access(&self, bookmark: &Bookmark);
}

/// Implementation of ActionService that uses an ActionResolver
pub struct ActionServiceImpl<R: BookmarkRepository> {
    resolver: Arc<dyn ActionResolver>,
    repository: Arc<R>,
}

impl<R: BookmarkRepository> ActionServiceImpl<R> {
    pub fn new(resolver: Arc<dyn ActionResolver>, repository: Arc<R>) -> Self {
        Self {
            resolver,
            repository,
        }
    }

    /// The one dispatch path: the action the bookmark's type resolves to, with these options
    fn execute_resolved(&self, bookmark: &Bookmark, options: ExecOptions) -> DomainResult<()> {
        let action = self.resolver.resolve_action(bookmark);
        debug!("Executing action: {}", action.description());
        action.execute_with(bookmark, options)
    }
}

impl<R: BookmarkRepository> ActionService for ActionServiceImpl<R> {
    #[instrument(skip(self, bookmark), level = "debug")]
    fn execute_default_action(&self, bookmark: &Bookmark) -> DomainResult<()> {
        // Before the action, so that a long-running or killed shell action is still counted
        self.record_access(bookmark);

        self.execute_resolved(bookmark, ExecOptions::default())
    }

    // todo: difference to default action execute
    #[instrument(skip(self), level = "debug")]
    fn execute_default_action_by_id(&self, id: i32) -> DomainResult<()> {
        // Get the bookmark
        let bookmark = ValidationHelper::validate_and_get_bookmark_domain(id, &*self.repository)?;

        // Execute the default action
        self.execute_default_action(&bookmark)
    }

    #[instrument(skip(self, bookmark), level = "debug")]
    fn execute_default_action_with_options(
        &self,
        bookmark: &Bookmark,
        no_edit: bool,
        script_args: &[String],
    ) -> DomainResult<()> {
        // Before the action, so that a long-running or killed shell action is still counted
        self.record_access(bookmark);

        self.execute_resolved(
            bookmark,
            ExecOptions {
                no_edit,
                script_args,
            },
        )
    }

    fn get_default_action_description(&self, bookmark: &Bookmark) -> &'static str {
        let action = self.resolver.resolve_action(bookmark);
        action.description()
    }

    #[instrument(skip(self, bookmark), level = "trace")]
    fn record_access(&self, bookmark: &Bookmark) {
        if let Some(id) = bookmark.id {
            if let Err(e) = self.repository.record_access(id) {
                warn!("Failed to record access for bookmark {}: {}", id, e);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::action::{BookmarkAction, ExecOptions};
    use crate::domain::action_resolver::ActionResolver;
    use crate::domain::bookmark::Bookmark;
    use crate::domain::tag::Tag;
    use crate::infrastructure::repositories::sqlite::repository::SqliteBookmarkRepository;
    use crate::util::testing::{init_test_env, EnvGuard};
    use std::collections::HashSet;
    use std::sync::Arc;
    use tempfile::TempDir;

    // Mock action for testing: records the options of its last run
    #[derive(Debug)]
    struct MockAction {
        description: &'static str,
        received: std::sync::Mutex<Option<(bool, Vec<String>)>>,
    }

    impl MockAction {
        fn new(description: &'static str) -> Self {
            Self {
                description,
                received: std::sync::Mutex::new(None),
            }
        }
    }

    impl BookmarkAction for MockAction {
        fn execute(&self, bookmark: &Bookmark) -> DomainResult<()> {
            self.execute_with(bookmark, ExecOptions::default())
        }

        fn execute_with(&self, _bookmark: &Bookmark, options: ExecOptions) -> DomainResult<()> {
            *self.received.lock().unwrap() = Some((options.no_edit, options.script_args.to_vec()));
            Ok(())
        }

        fn description(&self) -> &'static str {
            self.description
        }
    }

    // Mock action resolver for testing
    #[derive(Debug)]
    struct MockActionResolver {
        action: Arc<MockAction>,
    }

    impl MockActionResolver {
        fn new(action: Arc<MockAction>) -> Self {
            Self { action }
        }
    }

    impl ActionResolver for MockActionResolver {
        fn resolve_action(&self, _bookmark: &Bookmark) -> &dyn BookmarkAction {
            self.action.as_ref()
        }
    }

    // A private file DB per test: isolated from the shared test DB, and unlike `:memory:`
    // every pooled connection sees the same database.
    // The returned TempDir must stay alive as long as the repository is used.
    fn create_test_repository() -> (Arc<SqliteBookmarkRepository>, TempDir) {
        let dir = TempDir::new().expect("Could not create temp dir");
        let db_url = dir.path().join("action_service.db");
        let repository = SqliteBookmarkRepository::from_url(db_url.to_str().unwrap())
            .expect("Could not create test repository");

        (Arc::new(repository), dir)
    }

    fn create_test_bookmark_with_shell_tag() -> Bookmark {
        let mut tags = HashSet::new();
        tags.insert(Tag::new("_shell_").unwrap());

        Bookmark {
            id: Some(1),
            url: "echo 'test script'".to_string(),
            title: "Test Shell Script".to_string(),
            description: "".to_string(),
            tags,
            access_count: 0,
            created_at: Some(chrono::Utc::now()),
            updated_at: chrono::Utc::now(),
            embedding: None,
            content_hash: None,
            embeddable: false,
            file_path: None,
            file_mtime: None,
            file_hash: None,
            opener: None,
            accessed_at: None,
            verified_at: None,
        }
    }

    fn create_test_bookmark_without_shell_tag() -> Bookmark {
        let tags = HashSet::new();

        Bookmark {
            id: Some(2),
            url: "https://example.com".to_string(),
            title: "Test URL".to_string(),
            description: "".to_string(),
            tags,
            access_count: 0,
            created_at: Some(chrono::Utc::now()),
            updated_at: chrono::Utc::now(),
            embedding: None,
            content_hash: None,
            embeddable: false,
            file_path: None,
            file_mtime: None,
            file_hash: None,
            opener: None,
            accessed_at: None,
            verified_at: None,
        }
    }

    #[test]
    fn given_shell_bookmark_when_execute_default_action_with_no_edit_then_records_access() {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();

        let (repository, _db_dir) = create_test_repository();
        let mock_action = Arc::new(MockAction::new("Mock action"));
        let resolver = Arc::new(MockActionResolver::new(Arc::clone(&mock_action)));
        let service = ActionServiceImpl::new(resolver, Arc::clone(&repository));

        let bookmark = create_test_bookmark_with_shell_tag();

        // Add bookmark to repository for access recording
        let mut bookmark_copy = bookmark.clone();
        repository.add(&mut bookmark_copy).unwrap();
        let bookmark_id = bookmark_copy.id.unwrap();
        let stored_bookmark = repository.get_by_id(bookmark_id).unwrap().unwrap();
        assert_eq!(
            stored_bookmark.url, "echo 'test script'",
            "Test must act on the shell bookmark it added"
        );

        // Act
        let result = service.execute_default_action_with_options(&stored_bookmark, true, &[]);

        // Assert
        assert!(result.is_ok(), "Should execute successfully with no-edit");

        // Verify access was recorded
        let updated_bookmark = repository.get_by_id(bookmark_id).unwrap().unwrap();
        assert_eq!(
            updated_bookmark.access_count, 1,
            "Access count should be incremented"
        );
    }

    #[test]
    fn given_non_shell_bookmark_when_execute_default_action_with_no_edit_then_uses_normal_resolver()
    {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();

        let (repository, _db_dir) = create_test_repository();
        let mock_action = Arc::new(MockAction::new("Mock action"));
        let resolver = Arc::new(MockActionResolver::new(Arc::clone(&mock_action)));
        let service = ActionServiceImpl::new(resolver, Arc::clone(&repository));

        let bookmark = create_test_bookmark_without_shell_tag();

        // Add bookmark to repository for access recording
        let mut bookmark_copy = bookmark.clone();
        repository.add(&mut bookmark_copy).unwrap();
        let bookmark_id = bookmark_copy.id.unwrap();
        let stored_bookmark = repository.get_by_id(bookmark_id).unwrap().unwrap();

        // Act
        let result = service.execute_default_action_with_options(&stored_bookmark, true, &[]);

        // Assert
        assert!(result.is_ok(), "Should execute successfully");

        // Verify access was recorded
        let updated_bookmark = repository.get_by_id(bookmark_id).unwrap().unwrap();
        assert_eq!(
            updated_bookmark.access_count, 1,
            "Access count should be incremented"
        );
    }

    #[test]
    fn given_shell_bookmark_when_execute_default_action_with_no_edit_false_then_uses_normal_resolver(
    ) {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();

        let (repository, _db_dir) = create_test_repository();
        let mock_action = Arc::new(MockAction::new("Mock action"));
        let resolver = Arc::new(MockActionResolver::new(Arc::clone(&mock_action)));
        let service = ActionServiceImpl::new(resolver, Arc::clone(&repository));

        let bookmark = create_test_bookmark_with_shell_tag();

        // Add bookmark to repository for access recording
        let mut bookmark_copy = bookmark.clone();
        repository.add(&mut bookmark_copy).unwrap();
        let bookmark_id = bookmark_copy.id.unwrap();
        let stored_bookmark = repository.get_by_id(bookmark_id).unwrap().unwrap();
        assert_eq!(
            stored_bookmark.url, "echo 'test script'",
            "Test must act on the shell bookmark it added"
        );

        // Act
        let result = service.execute_default_action_with_options(&stored_bookmark, false, &[]);

        // Assert
        assert!(
            result.is_ok(),
            "Should execute successfully without no-edit"
        );

        // Verify access was recorded
        let updated_bookmark = repository.get_by_id(bookmark_id).unwrap().unwrap();
        assert_eq!(
            updated_bookmark.access_count, 1,
            "Access count should be incremented"
        );
    }

    #[test]
    fn given_script_args_without_no_edit_when_execute_with_options_then_resolved_action_gets_them()
    {
        // Arrange: `bkmr open 5 -- a b` without --no-edit dropped the arguments
        let (repository, _db_dir) = create_test_repository();
        let mock_action = Arc::new(MockAction::new("Mock action"));
        let resolver = Arc::new(MockActionResolver::new(Arc::clone(&mock_action)));
        let service = ActionServiceImpl::new(resolver, Arc::clone(&repository));
        let bookmark = create_test_bookmark_with_shell_tag();
        let args = vec!["a".to_string(), "b".to_string()];

        // Act
        service
            .execute_default_action_with_options(&bookmark, false, &args)
            .unwrap();

        // Assert: one dispatch path, with or without --no-edit
        let received = mock_action.received.lock().unwrap().clone();
        assert_eq!(received, Some((false, args)));
    }

    #[test]
    fn given_no_edit_when_execute_with_options_then_resolved_action_runs_it() {
        // Arrange: --no-edit no longer bypasses the resolver with a shell action of its own
        let (repository, _db_dir) = create_test_repository();
        let mock_action = Arc::new(MockAction::new("Mock action"));
        let resolver = Arc::new(MockActionResolver::new(Arc::clone(&mock_action)));
        let service = ActionServiceImpl::new(resolver, Arc::clone(&repository));
        let bookmark = create_test_bookmark_with_shell_tag();

        // Act
        service
            .execute_default_action_with_options(&bookmark, true, &[])
            .unwrap();

        // Assert
        let received = mock_action.received.lock().unwrap().clone();
        assert_eq!(received, Some((true, vec![])));
    }

    #[test]
    fn given_bookmark_without_id_when_execute_default_action_with_options_then_still_executes() {
        // Arrange
        let _env = init_test_env();
        let _guard = EnvGuard::new();

        let (repository, _db_dir) = create_test_repository();
        let mock_action = Arc::new(MockAction::new("Mock action"));
        let resolver = Arc::new(MockActionResolver::new(Arc::clone(&mock_action)));
        let service = ActionServiceImpl::new(resolver, Arc::clone(&repository));

        let mut bookmark = create_test_bookmark_with_shell_tag();
        bookmark.id = None; // Remove ID to test the case where access recording is skipped

        // Act
        let result = service.execute_default_action_with_options(&bookmark, true, &[]);

        // Assert
        assert!(
            result.is_ok(),
            "Should execute successfully even without bookmark ID"
        );
    }

    fn make_access_writes_fail(repository: &SqliteBookmarkRepository) {
        use diesel::RunQueryDsl;

        let mut conn = repository.get_connection().unwrap();
        diesel::sql_query(
            "CREATE TRIGGER fail_access_write BEFORE UPDATE ON bookmarks \
             BEGIN SELECT RAISE(ABORT, 'write refused'); END",
        )
        .execute(&mut conn)
        .unwrap();
    }

    #[test]
    fn given_failing_access_write_when_execute_default_action_then_action_still_runs() {
        let (repository, _db_dir) = create_test_repository();
        let mock_action = Arc::new(MockAction::new("Mock action"));
        let resolver = Arc::new(MockActionResolver::new(mock_action));
        let service = ActionServiceImpl::new(resolver, Arc::clone(&repository));
        let mut bookmark = create_test_bookmark_without_shell_tag();
        repository.add(&mut bookmark).unwrap();
        make_access_writes_fail(&repository);

        let result = service.execute_default_action(&bookmark);

        assert!(result.is_ok(), "got {:?}", result);
    }

    #[test]
    fn given_failing_access_write_when_execute_with_options_then_action_still_runs() {
        let (repository, _db_dir) = create_test_repository();
        let mock_action = Arc::new(MockAction::new("Mock action"));
        let resolver = Arc::new(MockActionResolver::new(mock_action));
        let service = ActionServiceImpl::new(resolver, Arc::clone(&repository));
        let mut bookmark = create_test_bookmark_without_shell_tag();
        repository.add(&mut bookmark).unwrap();
        make_access_writes_fail(&repository);

        let result = service.execute_default_action_with_options(&bookmark, false, &[]);

        assert!(result.is_ok(), "got {:?}", result);
    }

    #[test]
    fn given_concurrent_accesses_when_recorded_then_every_access_is_counted() {
        const THREADS: usize = 4;
        const ACCESSES_PER_THREAD: usize = 25;

        let (repository, _db_dir) = create_test_repository();
        let mut bookmark = create_test_bookmark_without_shell_tag();
        repository.add(&mut bookmark).unwrap();
        let id = bookmark.id.unwrap();

        let workers: Vec<_> = (0..THREADS)
            .map(|worker| {
                let repository = Arc::clone(&repository);
                std::thread::spawn(move || {
                    for access in 0..ACCESSES_PER_THREAD {
                        repository.record_access(id).map_err(|error| {
                            format!("worker {worker}, access {access}: {error}")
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
        assert!(failures.is_empty(), "record_access failed: {failures:?}");

        let stored = repository.get_by_id(id).unwrap().unwrap();
        assert_eq!(stored.access_count as usize, THREADS * ACCESSES_PER_THREAD);
    }
}
