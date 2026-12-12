use crate::application::actions::{
    EnvAction, MarkdownAction, MemoryAction, ShellAction, SnippetAction, TextAction, UriAction,
};
use crate::application::error::ApplicationResult;
use crate::application::services::action_service::{ActionService, ActionServiceImpl};
use crate::application::services::blob_service::{BlobService, BlobServiceImpl};
use crate::application::services::bookmark_service::BookmarkService;
use crate::application::services::interpolation_service::InterpolationService;
use crate::application::services::tag_service::TagService;
use crate::application::services::template_service::TemplateService;
use crate::application::{
    BookmarkServiceImpl, InterpolationServiceImpl, TagServiceImpl, TemplateServiceImpl,
};
use crate::config::Settings;
use crate::domain::action::BookmarkAction;
use crate::domain::action_resolver::{ActionResolver, SystemTagActionResolver};
use crate::domain::embedding::Embedder;
use crate::domain::history_retention::HistoryRetention;
use crate::domain::repositories::vector_repository::VectorRepository;
use crate::domain::services::clipboard::ClipboardService;
use crate::infrastructure::clipboard::ClipboardServiceImpl;
use crate::infrastructure::embeddings::FastEmbedEmbedding;
use crate::infrastructure::interpolation::minijinja_engine::{
    MiniJinjaEngine, SystemShellExecutor,
};
use crate::infrastructure::repositories::file_import_repository::FileImportRepository;
use crate::infrastructure::repositories::sqlite::repository::SqliteBookmarkRepository;
use crate::infrastructure::repositories::sqlite::vector_repository::SqliteVectorRepository;
use std::path::Path;
use std::sync::Arc;
use tracing::{debug, info, warn};

/// Production service container - single source of truth for service creation
pub struct ServiceContainer {
    // Core services
    pub bookmark_repository: Arc<SqliteBookmarkRepository>,
    pub embedder: Arc<dyn Embedder>,
    pub vector_repository: Arc<dyn VectorRepository>,
    pub bookmark_service: Arc<dyn BookmarkService>,
    pub tag_service: Arc<dyn TagService>,
    pub action_service: Arc<dyn ActionService>,
    pub blob_service: Arc<dyn BlobService>,

    // Utility services
    pub clipboard_service: Arc<dyn ClipboardService>,
    pub interpolation_service: Arc<dyn InterpolationService>,
    pub template_service: Arc<dyn TemplateService>,
}

impl ServiceContainer {
    /// Create all services with explicit dependency injection
    pub fn new(config: &Settings) -> ApplicationResult<Self> {
        debug!(db_url = %config.db_url, "Creating ServiceContainer");

        // Base infrastructure
        let bookmark_repository =
            Self::create_repository(&config.db_url, config.history.retention)?;
        let embedder = Self::create_embedder(config)?;
        let vector_repository = Self::create_vector_repository(&config.db_url, &embedder)?;
        let clipboard_service = Arc::new(ClipboardServiceImpl::new());
        let interpolation_service = Self::create_interpolation_service();
        let template_service = Self::create_template_service();

        // Application services with explicit DI
        let bookmark_service = Arc::new(
            BookmarkServiceImpl::new(
                bookmark_repository.clone(),
                embedder.clone(),
                vector_repository.clone(),
                Arc::new(FileImportRepository::new()),
            )
            .with_embedding_policy(config.embeddings.policy)
            .with_base_paths(config.base_paths.clone()),
        );

        let tag_service = Arc::new(TagServiceImpl::new(bookmark_repository.clone()));

        let blob_service = Arc::new(BlobServiceImpl::new(
            bookmark_repository.clone(),
            config.blobs.max_size,
        ));

        let action_service = Self::create_action_service(
            &bookmark_repository,
            &interpolation_service,
            &(clipboard_service.clone() as Arc<dyn ClipboardService>),
            config,
        )?;

        info!("ServiceContainer initialized");
        Ok(Self {
            bookmark_repository,
            embedder,
            vector_repository,
            bookmark_service,
            tag_service,
            action_service,
            blob_service,
            clipboard_service,
            interpolation_service,
            template_service,
        })
    }

    fn create_repository(
        db_url: &str,
        history_retention: HistoryRetention,
    ) -> ApplicationResult<Arc<SqliteBookmarkRepository>> {
        // Checked before opening: SQLite would create an empty database instead. The caller
        // reports the error; main prints it and exits.
        if !Path::new(db_url).exists() {
            debug!(db_url = %db_url, "Database not found");
            return Err(
                crate::application::error::ApplicationError::DatabaseNotFound(db_url.to_string()),
            );
        }

        // Create the repository, runs all migrations
        let repository = SqliteBookmarkRepository::from_url(db_url)
            .map_err(|e| {
                crate::application::error::ApplicationError::Other(format!(
                    "Failed to create SQLite bookmark repository: {}",
                    e
                ))
            })?
            .with_history_retention(history_retention);

        // Applies a lowered limit to every bookmark, deleted ones included. Only writes when some
        // history is over its limit. A failure (database busy beyond the timeout) must not stop
        // the command; the next start tries again.
        if let Err(e) = repository.trim_all_history() {
            warn!(error = %e, "Could not trim history to the configured limits");
        }

        Ok(Arc::new(repository))
    }

    fn create_embedder(config: &Settings) -> ApplicationResult<Arc<dyn Embedder>> {
        let model_name = &config.embeddings.model;
        debug!(model = %model_name, "Creating embedder");
        let model = FastEmbedEmbedding::model_from_name(model_name).map_err(|e| {
            crate::application::error::ApplicationError::Other(format!(
                "Invalid embedding model '{}': {}",
                model_name, e
            ))
        })?;
        // FastEmbedEmbedding is lazy — the ONNX model is only loaded on
        // first embed call, so this is fast and won't block startup.
        let embedder = FastEmbedEmbedding::new(model);
        Ok(Arc::new(embedder))
    }

    fn create_vector_repository(
        db_url: &str,
        embedder: &Arc<dyn Embedder>,
    ) -> ApplicationResult<Arc<dyn VectorRepository>> {
        let repo = SqliteVectorRepository::new(db_url).map_err(|e| {
            crate::application::error::ApplicationError::Other(format!(
                "Failed to create vector repository: {}",
                e
            ))
        })?;
        // Initialize the virtual table with the embedder's dimensions
        repo.init_vec_table(embedder.dimensions()).map_err(|e| {
            crate::application::error::ApplicationError::Other(format!(
                "Failed to initialize vec_bookmarks table: {}",
                e
            ))
        })?;
        Ok(Arc::new(repo))
    }

    fn create_interpolation_service() -> Arc<dyn InterpolationService> {
        let shell_executor = Arc::new(SystemShellExecutor::new());
        let interpolation_engine = Arc::new(MiniJinjaEngine::new(shell_executor));
        Arc::new(InterpolationServiceImpl::new(interpolation_engine))
    }

    fn create_template_service() -> Arc<dyn TemplateService> {
        Arc::new(TemplateServiceImpl::new())
    }

    fn create_action_service(
        repository: &Arc<SqliteBookmarkRepository>,
        interpolation_service: &Arc<dyn InterpolationService>,
        clipboard_service: &Arc<dyn ClipboardService>,
        config: &Settings,
    ) -> ApplicationResult<Arc<dyn ActionService>> {
        let resolver = Self::create_action_resolver(
            repository,
            interpolation_service,
            clipboard_service,
            config,
        )?;
        Ok(Arc::new(ActionServiceImpl::new(
            resolver,
            repository.clone(),
        )))
    }

    fn create_action_resolver(
        repository: &Arc<SqliteBookmarkRepository>,
        interpolation_service: &Arc<dyn InterpolationService>,
        clipboard_service: &Arc<dyn ClipboardService>,
        config: &Settings,
    ) -> ApplicationResult<Arc<dyn ActionResolver>> {
        // Create all actions with explicit dependencies
        let uri_action: Box<dyn BookmarkAction> =
            Box::new(UriAction::new(interpolation_service.clone()));

        let snippet_action: Box<dyn BookmarkAction> = Box::new(SnippetAction::new(
            clipboard_service.clone(),
            interpolation_service.clone(),
        ));

        let text_action: Box<dyn BookmarkAction> = Box::new(TextAction::new(
            clipboard_service.clone(),
            interpolation_service.clone(),
        ));

        let shell_action: Box<dyn BookmarkAction> = Box::new(ShellAction::new(
            interpolation_service.clone(),
            config.shell_opts.interactive,
        ));

        let markdown_action: Box<dyn BookmarkAction> =
            Box::new(MarkdownAction::new(repository.clone()));

        let env_action: Box<dyn BookmarkAction> =
            Box::new(EnvAction::new(interpolation_service.clone()));

        let memory_action: Box<dyn BookmarkAction> = Box::new(MemoryAction::new());

        Ok(Arc::new(SystemTagActionResolver::new(
            uri_action,
            snippet_action,
            text_action,
            shell_action,
            markdown_action,
            env_action,
            memory_action,
        )))
    }
}

impl std::fmt::Debug for ServiceContainer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServiceContainer")
            .field("bookmark_repository", &"Arc<SqliteBookmarkRepository>")
            .field("embedder", &"Arc<dyn Embedder>")
            .field("vector_repository", &"Arc<dyn VectorRepository>")
            .field("bookmark_service", &"Arc<dyn BookmarkService>")
            .field("tag_service", &"Arc<dyn TagService>")
            .field("action_service", &"Arc<dyn ActionService>")
            .field("clipboard_service", &"Arc<dyn ClipboardService>")
            .field("interpolation_service", &"Arc<dyn InterpolationService>")
            .field("template_service", &"Arc<dyn TemplateService>")
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::error::ApplicationError;

    #[test]
    fn given_history_over_a_lowered_limit_when_creating_repository_then_it_is_trimmed() {
        use crate::domain::bookmark::Bookmark;
        use crate::domain::repositories::repository::BookmarkRepository;
        use crate::domain::tag::Tag;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bkmr.db");
        let db_url = db_path.to_string_lossy().to_string();
        let before = SqliteBookmarkRepository::from_url(&db_url).unwrap();
        let tags = [Tag::new("_env_").unwrap()].into_iter().collect();
        let mut secret = Bookmark::new("export TOKEN=v1", "Token", "", tags).unwrap();
        before.add(&mut secret).unwrap();
        let id = secret.id.unwrap();
        before.delete(id).unwrap();
        assert_eq!(before.count_history(id).unwrap(), 1);

        let repository = ServiceContainer::create_repository(
            &db_url,
            HistoryRetention {
                env: 0,
                ..HistoryRetention::default()
            },
        )
        .unwrap();

        assert_eq!(repository.count_history(id).unwrap(), 0);
    }

    #[test]
    fn given_missing_database_when_creating_repository_then_returns_error_instead_of_exiting() {
        // A library caller (the LSP, a test) must get a Result it can handle
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.db");

        let result = ServiceContainer::create_repository(
            &missing.to_string_lossy(),
            HistoryRetention::default(),
        );

        match result {
            Err(ApplicationError::DatabaseNotFound(path)) => {
                assert_eq!(path, missing.to_string_lossy())
            }
            other => panic!("expected DatabaseNotFound, got {:?}", other.map(|_| ())),
        }
    }
}
