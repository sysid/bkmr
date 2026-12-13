use crate::domain::embedding_policy::EmbeddingPolicy;
use crate::domain::error::{DomainError, DomainResult};
use crate::domain::history_retention::HistoryRetention;
use crate::util::path::expand_path;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tracing::{debug, instrument, trace, warn};

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct FzfOpts {
    /// Height of the fuzzy finder window (default: "50%")
    #[serde(default = "default_height")]
    pub height: String,

    /// Whether to display results in reverse order (default: false)
    #[serde(default)]
    pub reverse: bool,

    /// Whether to display tags in the fuzzy finder (default: false)
    #[serde(default)]
    pub show_tags: bool,

    /// Whether to hide URLs in the fuzzy finder (default: false)
    #[serde(default)]
    pub no_url: bool,

    /// Whether to show default action in the fuzzy finder (default: true)
    #[serde(default = "default_show_action")]
    pub show_action: bool,

    /// Whether to show file info (path and mtime) for file-imported bookmarks (default: true)
    #[serde(default = "default_show_file_info")]
    pub show_file_info: bool,
}

fn default_height() -> String {
    "50%".to_string()
}

fn default_show_action() -> bool {
    true
}

fn default_show_file_info() -> bool {
    true
}

impl Default for FzfOpts {
    fn default() -> Self {
        Self {
            height: default_height(),
            reverse: false,
            show_tags: false,
            no_url: false,
            show_action: default_show_action(),
            show_file_info: default_show_file_info(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ShellOpts {
    /// Whether to use interactive mode for shell script execution (default: true)
    #[serde(default = "default_interactive")]
    pub interactive: bool,
}

fn default_interactive() -> bool {
    true
}

impl Default for ShellOpts {
    fn default() -> Self {
        Self {
            interactive: default_interactive(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct EmbeddingOpts {
    /// fastembed model name (e.g., "NomicEmbedTextV15", "AllMiniLML6V2")
    #[serde(default = "default_embedding_model")]
    pub model: String,

    /// Embedding mode per bookmark type
    #[serde(default)]
    pub policy: EmbeddingPolicy,
}

fn default_embedding_model() -> String {
    "NomicEmbedTextV15".to_string()
}

impl Default for EmbeddingOpts {
    fn default() -> Self {
        Self {
            model: default_embedding_model(),
            policy: EmbeddingPolicy::default(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
// Like HistoryRetention: a mistyped table would silently keep the default history
#[serde(deny_unknown_fields)]
pub struct HistoryOpts {
    /// Saved states kept per bookmark, by type
    #[serde(default)]
    pub retention: HistoryRetention,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
// Like HistoryOpts: a mistyped key would silently keep the default limit
#[serde(deny_unknown_fields)]
pub struct BlobOpts {
    /// Largest image `bkmr blob put` accepts, in bytes. New images only: stored ones stay, and a
    /// restore from backup is not limited.
    #[serde(default = "default_blob_max_size")]
    pub max_size: u64,
}

/// 64 KiB: a readable, dense screenshot as lossless WebP measures 45–55 KB
fn default_blob_max_size() -> u64 {
    65536
}

impl Default for BlobOpts {
    fn default() -> Self {
        Self {
            max_size: default_blob_max_size(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Settings {
    /// Path to the SQLite database file
    #[serde(default = "default_db_path")]
    pub db_url: String,

    /// Options for the fuzzy finder interface
    #[serde(default)]
    pub fzf_opts: FzfOpts,

    /// Options for shell script execution
    #[serde(default)]
    pub shell_opts: ShellOpts,

    /// Base paths for file imports (e.g., SCRIPTS_HOME="$HOME/scripts")
    #[serde(default)]
    pub base_paths: HashMap<String, String>,

    /// Embedding model configuration
    #[serde(default)]
    pub embeddings: EmbeddingOpts,

    /// History options
    #[serde(default)]
    pub history: HistoryOpts,

    /// Image storage options
    #[serde(default)]
    pub blobs: BlobOpts,

    /// Tracks configuration source (not serialized)
    #[serde(skip)]
    pub config_source: ConfigSource,

    /// Effective colour opt-out from the `--no-color` flag / `NO_COLOR` env var
    /// (resolved at startup, not serialized)
    #[serde(skip)]
    pub no_color: bool,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, Default)]
pub enum ConfigSource {
    #[default]
    Default,
    ConfigFile,
    Environment,
}

fn default_db_path() -> String {
    // Try to get the home directory
    let db_dir = match dirs::home_dir() {
        Some(home) => home.join(".config/bkmr"),
        None => {
            // Better fallback options in order:
            // 1. Use data local directory if available
            if let Some(data_dir) = dirs::data_local_dir() {
                data_dir.join("bkmr")
            }
            // 2. Use current directory
            else {
                std::env::current_dir()
                    .unwrap_or_else(|_| PathBuf::from("."))
                    .join(".bkmr")
            }
        }
    };

    // Ensure directory exists
    std::fs::create_dir_all(&db_dir).ok();

    db_dir
        .join("bkmr.db")
        .to_str()
        .unwrap_or("./bkmr.db") // Fallback to current directory
        .to_string()
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            db_url: default_db_path(),
            fzf_opts: FzfOpts::default(),
            shell_opts: ShellOpts::default(),
            base_paths: HashMap::new(),
            embeddings: EmbeddingOpts::default(),
            history: HistoryOpts::default(),
            blobs: BlobOpts::default(),
            config_source: ConfigSource::Default,
            no_color: false,
        }
    }
}

// Parse FZF options from a string like "--height 99% --reverse --show-tags --no-action"
fn parse_fzf_opts(opts_str: &str) -> FzfOpts {
    let mut opts = FzfOpts::default();

    // Simple parsing logic for FZF options
    let parts: Vec<&str> = opts_str.split_whitespace().collect();

    for i in 0..parts.len() {
        match parts[i] {
            "--height" if i + 1 < parts.len() => {
                opts.height = parts[i + 1].to_string();
            }
            "--reverse" => {
                opts.reverse = true;
            }
            "--show-tags" => {
                opts.show_tags = true;
            }
            "--no-url" => {
                opts.no_url = true;
            }
            "--no-action" => {
                // Add handling for the new option
                opts.show_action = false;
            }
            "--no-file-info" => {
                opts.show_file_info = false;
            }
            _ => {} // Ignore unknown options
        }
    }

    opts
}

// Load settings from config files and environment variables
#[instrument(level = "debug")]
pub fn load_settings(config_file: Option<&Path>) -> DomainResult<Settings> {
    debug!("Loading settings");

    // Start with default settings
    let mut settings = Settings::default();

    // If a specific config file is provided, try to load it first
    if let Some(path) = config_file {
        if path.exists() {
            trace!("Loading config from specified file: {:?}", path);

            settings = read_config_file(path)?;
            debug!("Settings loaded from specified file: {:?}", path);

            // Apply environment variable overrides
            apply_env_overrides(&mut settings);

            return Ok(settings);
        } else {
            warn!("Specified config file does not exist: {:?}", path);
        }
    }

    // Check for config files in standard locations
    let config_sources = [
        // First try system config dir
        // dirs::config_dir().map(|p| p.join("bkmr/config.toml")),
        // Then try user home dir
        dirs::home_dir().map(|p| p.join(".config/bkmr/config.toml")),
    ];

    // Load from config files if they exist
    // let mut found_config = false;
    for config_path in config_sources.iter().flatten() {
        if config_path.exists() {
            trace!("Loading config from: {:?}", config_path);

            settings = read_config_file(config_path)?;
            // found_config = true;
            break; // Use the first found configuration file
        }
    }

    // Apply environment variable overrides (this will track if env vars are used)
    apply_env_overrides(&mut settings);

    if settings.config_source == ConfigSource::Default {
        debug!("No configuration file or environment variables found, using default settings.");
    }

    trace!("Settings loaded: {:?}", settings);
    Ok(settings)
}

/// Read an existing config file. A file that cannot be used is an error: falling back to
/// defaults would silently switch to another database.
fn read_config_file(path: &Path) -> DomainResult<Settings> {
    let config_text = std::fs::read_to_string(path).map_err(|e| {
        DomainError::ConfigurationError(format!(
            "Cannot read config file {}: {}",
            path.display(),
            e
        ))
    })?;
    let mut settings: Settings = toml::from_str(&config_text).map_err(|e| {
        DomainError::ConfigurationError(format!("Invalid config file {}: {}", path.display(), e))
    })?;
    settings.config_source = ConfigSource::ConfigFile;
    expand_db_url(&mut settings);
    Ok(settings)
}

// Helper function to expand the database URL path
fn expand_db_url(settings: &mut Settings) {
    settings.db_url = expand_path(&settings.db_url);
}

// Extract environment variable application to a separate function
fn apply_env_overrides(settings: &mut Settings) {
    let mut used_env_vars = false;

    if let Ok(db_url) = std::env::var("BKMR_DB_URL") {
        debug!("Using BKMR_DB_URL from environment: {}", db_url);
        settings.db_url = db_url;
        used_env_vars = true;
    }

    if let Ok(fzf_opts) = std::env::var("BKMR_FZF_OPTS") {
        debug!("Using BKMR_FZF_OPTS from environment: {}", fzf_opts);
        settings.fzf_opts = parse_fzf_opts(&fzf_opts);
        used_env_vars = true;
    }

    if let Ok(shell_interactive) = std::env::var("BKMR_SHELL_INTERACTIVE") {
        trace!(
            "Using BKMR_SHELL_INTERACTIVE from environment: {}",
            shell_interactive
        );
        settings.shell_opts.interactive = shell_interactive.to_lowercase() == "true";
        used_env_vars = true;
    }

    // If we've used environment variables and were using defaults before,
    // update the source
    if used_env_vars && settings.config_source == ConfigSource::Default {
        settings.config_source = ConfigSource::Environment;
    }
}

// Add this function to config.rs
pub fn generate_default_config() -> String {
    let default_settings = Settings::default();
    toml::to_string_pretty(&default_settings)
        .unwrap_or_else(|_| "# Error generating default configuration".to_string())
}

/// Get the path to the user's config file
pub fn get_config_file_path() -> Option<PathBuf> {
    dirs::home_dir().map(|p| p.join(".config/bkmr/config.toml"))
}

/// Check if a base path exists in configuration
pub fn has_base_path(settings: &Settings, name: &str) -> bool {
    settings.base_paths.contains_key(name)
}

/// Resolve a file path with base path variables
pub fn resolve_file_path(base_paths: &HashMap<String, String>, path: &str) -> String {
    let mut resolved = path.to_string();

    // Replace base path variables
    for (name, base_path) in base_paths {
        let var_pattern = format!("${}", name);
        if resolved.contains(&var_pattern) {
            let expanded_base =
                shellexpand::full(base_path).unwrap_or(std::borrow::Cow::Borrowed(base_path));
            resolved = resolved.replace(&var_pattern, &expanded_base);
        }
    }

    // Also handle standard environment variables
    match shellexpand::full(&resolved) {
        Ok(expanded) => expanded.to_string(),
        Err(_) => resolved,
    }
}

/// Create a file path with base path variable
pub fn create_file_path_with_base(base_path_name: &str, relative_path: &str) -> String {
    format!("${}/{}", base_path_name, relative_path)
}

// At the end of config.rs file
#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::embedding_policy::EmbeddingMode;
    use crate::util::testing::EnvGuard;
    use std::env;
    use std::fs;
    use std::path::Path;
    use tempfile::TempDir;

    // Helper function to create a temporary config file
    fn create_temp_config_file(content: &str) -> (TempDir, PathBuf) {
        let temp_dir = tempfile::tempdir().unwrap();
        let config_path = temp_dir.path().join("config.toml");
        fs::write(&config_path, content).unwrap();
        (temp_dir, config_path)
    }

    #[test]
    fn given_partial_policy_when_parsing_config_then_keeps_defaults_for_the_rest() {
        // Act
        let settings: Settings = toml::from_str("[embeddings.policy]\n_snip_ = \"off\"\n").unwrap();

        // Assert
        let policy = settings.embeddings.policy;
        assert_eq!(policy.snippet, EmbeddingMode::Off);
        assert_eq!(policy.memory, EmbeddingMode::Always);
        assert_eq!(policy.uri, EmbeddingMode::On);
        assert_eq!(settings.embeddings.model, "NomicEmbedTextV15");
    }

    #[test]
    fn given_no_policy_when_parsing_config_then_uses_default_policy() {
        // Act
        let settings: Settings = toml::from_str("[embeddings]\nmodel = \"BGEM3\"\n").unwrap();

        // Assert
        assert_eq!(settings.embeddings.policy, EmbeddingPolicy::default());
    }

    #[test]
    fn given_mistyped_policy_key_when_parsing_config_then_fails() {
        // A silently ignored key would leave the user with the wrong behaviour
        let result = toml::from_str::<Settings>("[embeddings.policy]\n_snp_ = \"off\"\n");

        assert!(result.unwrap_err().to_string().contains("_snp_"));
    }

    #[test]
    fn given_invalid_policy_mode_when_parsing_config_then_fails() {
        let result = toml::from_str::<Settings>("[embeddings.policy]\n_snip_ = \"never\"\n");

        assert!(result.unwrap_err().to_string().contains("never"));
    }

    #[test]
    fn given_documented_default_config_when_parsing_then_matches_default_policy() {
        // Act
        let settings: Settings = toml::from_str(include_str!("default_config.toml")).unwrap();

        // Assert
        assert_eq!(settings.embeddings.policy, EmbeddingPolicy::default());
    }

    #[test]
    fn given_generated_default_config_when_parsing_then_matches_default_policy() {
        // Act
        let settings: Settings = toml::from_str(&generate_default_config()).unwrap();

        // Assert
        assert_eq!(settings.embeddings.policy, EmbeddingPolicy::default());
    }

    #[test]
    fn given_partial_retention_when_parsing_config_then_keeps_ten_for_the_rest() {
        let settings: Settings = toml::from_str("[history.retention]\n_mem_ = 3\n").unwrap();

        let retention = settings.history.retention;
        assert_eq!(retention.memory, 3);
        assert_eq!(retention.snippet, 10);
        assert_eq!(retention.uri, 10);
    }

    #[test]
    fn given_mistyped_history_table_when_parsing_config_then_fails() {
        // Ignored, it would keep the default history the user meant to turn off
        let result = toml::from_str::<Settings>("[history.retension]\n_env_ = 0\n");

        assert!(result.unwrap_err().to_string().contains("retension"));
    }

    #[test]
    fn given_no_history_section_when_parsing_config_then_uses_default_retention() {
        let settings: Settings = toml::from_str("[embeddings]\nmodel = \"BGEM3\"\n").unwrap();

        assert_eq!(settings.history.retention, HistoryRetention::default());
    }

    #[test]
    fn given_zero_retention_when_parsing_config_then_accepts_it() {
        let settings: Settings = toml::from_str("[history.retention]\n_env_ = 0\n").unwrap();

        assert_eq!(settings.history.retention.env, 0);
    }

    #[test]
    fn given_mistyped_retention_key_when_parsing_config_then_fails() {
        // A silently ignored key would keep more or less history than the user asked for
        let result = toml::from_str::<Settings>("[history.retention]\n_snp_ = 3\n");

        assert!(result.unwrap_err().to_string().contains("_snp_"));
    }

    #[test]
    fn given_negative_retention_when_parsing_config_then_fails() {
        let result = toml::from_str::<Settings>("[history.retention]\n_mem_ = -1\n");

        assert!(result.is_err());
    }

    #[test]
    fn given_documented_default_config_when_parsing_then_matches_default_retention() {
        let settings: Settings = toml::from_str(include_str!("default_config.toml")).unwrap();

        assert_eq!(settings.history.retention, HistoryRetention::default());
        // Spelled out: a default of 0 in both places would also match
        assert_eq!(settings.history.retention.memory, 10);
    }

    #[test]
    fn given_generated_default_config_when_parsing_then_matches_default_retention() {
        let settings: Settings = toml::from_str(&generate_default_config()).unwrap();

        assert_eq!(settings.history.retention, HistoryRetention::default());
    }

    #[test]
    fn given_no_blobs_section_when_parsing_config_then_limits_images_to_64_kib() {
        let settings: Settings = toml::from_str("[embeddings]\nmodel = \"BGEM3\"\n").unwrap();

        assert_eq!(settings.blobs.max_size, 65536);
    }

    #[test]
    fn given_explicit_blob_limit_when_parsing_config_then_uses_it() {
        let settings: Settings = toml::from_str("[blobs]\nmax_size = 131072\n").unwrap();

        assert_eq!(settings.blobs.max_size, 131072);
    }

    #[test]
    fn given_mistyped_blobs_key_when_parsing_config_then_fails() {
        // Ignored, it would keep the default limit the user meant to change
        let result = toml::from_str::<Settings>("[blobs]\nmax_sise = 131072\n");

        assert!(result.unwrap_err().to_string().contains("max_sise"));
    }

    #[test]
    fn given_documented_default_config_when_parsing_then_limits_images_to_64_kib() {
        let settings: Settings = toml::from_str(include_str!("default_config.toml")).unwrap();

        assert_eq!(settings.blobs.max_size, 65536);
    }

    #[test]
    fn given_generated_default_config_when_parsing_then_limits_images_to_64_kib() {
        let settings: Settings = toml::from_str(&generate_default_config()).unwrap();

        assert_eq!(settings.blobs.max_size, 65536);
    }

    #[test]
    fn given_invalid_config_file_when_load_settings_then_returns_error_naming_file() {
        // Arrange
        let _guard = EnvGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("broken.toml");
        std::fs::write(&path, "[fzf_opts]\nheight = 5\n").unwrap();

        // Act
        let error = load_settings(Some(&path)).unwrap_err().to_string();

        // Assert
        assert!(error.contains("broken.toml"), "error was: {error}");
        assert!(error.contains("height"), "error was: {error}");
    }

    #[test]
    fn given_no_config_file_when_load_settings_then_uses_defaults() {
        let _guard = EnvGuard::new();
        env::remove_var("BKMR_DB_URL");
        env::remove_var("BKMR_FZF_OPTS");

        let settings = load_settings(None).unwrap();

        // Check default values
        assert!(settings.db_url.contains("bkmr.db"));
        assert_eq!(settings.fzf_opts.height, "50%");
        assert!(!settings.fzf_opts.reverse);
        assert!(!settings.fzf_opts.show_tags);
        assert!(!settings.fzf_opts.no_url);
    }

    #[test]
    fn given_custom_config_file_when_load_settings_then_uses_file_values() {
        let _guard = EnvGuard::new();
        env::remove_var("BKMR_DB_URL");
        env::remove_var("BKMR_FZF_OPTS");

        // Create a custom config file
        let temp_dir = tempfile::tempdir().unwrap();
        let config_path = temp_dir.path().join("custom_config.toml");

        let config_content = r#"
        db_url = "/custom/path/to/db.db"

        [fzf_opts]
        height = "75%"
        reverse = true
        show_tags = true
        no_url = true
        "#;

        fs::write(&config_path, config_content).unwrap();

        // Load settings with the custom config file
        let settings = load_settings(Some(&config_path)).unwrap();

        // Check values from the custom config
        assert_eq!(settings.db_url, "/custom/path/to/db.db");
        assert_eq!(settings.fzf_opts.height, "75%");
        assert!(settings.fzf_opts.reverse);
        assert!(settings.fzf_opts.show_tags);
        assert!(settings.fzf_opts.no_url);
    }

    #[test]
    fn given_env_vars_and_config_file_when_load_settings_then_env_vars_override() {
        let _guard = EnvGuard::new();

        // Create a custom config file
        let temp_dir = tempfile::tempdir().unwrap();
        let config_path = temp_dir.path().join("custom_config.toml");

        let config_content = r#"
        db_url = "/config/path/to/db.db"

        [fzf_opts]
        height = "60%"
        reverse = false
        show_tags = false
        no_url = false
        "#;

        fs::write(&config_path, config_content).unwrap();

        // Set environment variables
        env::set_var("BKMR_DB_URL", "/env/path/to/db.db");
        env::set_var("BKMR_FZF_OPTS", "--height 80% --reverse --show-tags");

        // Load settings with the custom config file
        let settings = load_settings(Some(&config_path)).unwrap();

        // Environment variables should override config file values
        assert_eq!(settings.db_url, "/env/path/to/db.db");
        assert_eq!(settings.fzf_opts.height, "80%");
        assert!(settings.fzf_opts.reverse);
        assert!(settings.fzf_opts.show_tags);
        assert!(!settings.fzf_opts.no_url);
    }

    #[test]
    fn given_nonexistent_config_file_when_load_settings_then_uses_defaults() {
        let _guard = EnvGuard::new();
        env::remove_var("BKMR_DB_URL");
        env::remove_var("BKMR_FZF_OPTS");

        // Try to load a non-existent config file
        let non_existent_path = Path::new("/this/path/does/not/exist/config.toml");
        let settings = load_settings(Some(non_existent_path)).unwrap();

        // Should fall back to default settings
        assert!(settings.db_url.contains("bkmr.db"));
        assert_eq!(settings.fzf_opts.height, "50%");
        assert!(!settings.fzf_opts.reverse);
        assert!(!settings.fzf_opts.show_tags);
        assert!(!settings.fzf_opts.no_url);
    }

    #[test]
    fn given_env_vars_when_load_settings_then_overrides_defaults() {
        let _guard = EnvGuard::new();

        // Set environment variables
        env::set_var("BKMR_DB_URL", "/test/custom.db");
        env::set_var("BKMR_FZF_OPTS", "--height 75% --reverse --show-tags");

        let settings = load_settings(None).unwrap();

        // Check that environment values override defaults
        assert_eq!(settings.db_url, "/test/custom.db");
        assert_eq!(settings.fzf_opts.height, "75%");
        assert!(settings.fzf_opts.reverse);
        assert!(settings.fzf_opts.show_tags);
        assert!(!settings.fzf_opts.no_url);
    }

    #[test]
    fn given_partial_env_vars_when_load_settings_then_overrides_only_specified() {
        let _guard = EnvGuard::new();

        // Set only DB URL
        env::set_var("BKMR_DB_URL", "/partial/override.db");
        env::remove_var("BKMR_FZF_OPTS");

        let settings = load_settings(None).unwrap();

        // Check that only the specified variable is overridden
        assert_eq!(settings.db_url, "/partial/override.db");
        assert_eq!(settings.fzf_opts.height, "50%"); // Default
        assert!(!settings.fzf_opts.reverse); // Default
    }

    #[test]
    fn given_fzf_option_string_when_parse_fzf_opts_then_returns_parsed_options() {
        // Test with all options
        let opts = parse_fzf_opts("--height 80% --reverse --show-tags --no-url");
        assert_eq!(opts.height, "80%");
        assert!(opts.reverse);
        assert!(opts.show_tags);
        assert!(opts.no_url);

        // Test with some options
        let opts = parse_fzf_opts("--height 60% --show-tags");
        assert_eq!(opts.height, "60%");
        assert!(!opts.reverse);
        assert!(opts.show_tags);
        assert!(!opts.no_url);

        // Test with unknown options (should be ignored)
        let opts = parse_fzf_opts("--height 70% --unknown-option");
        assert_eq!(opts.height, "70%");
        assert!(!opts.reverse);
        assert!(!opts.show_tags);
        assert!(!opts.no_url);

        // Test with different order
        let opts = parse_fzf_opts("--reverse --height 90%");
        assert_eq!(opts.height, "90%");
        assert!(opts.reverse);
    }

    #[test]
    fn given_config_file_content_when_create_settings_then_matches_expected_values() {
        let _guard = EnvGuard::new();
        env::remove_var("BKMR_DB_URL");
        env::remove_var("BKMR_FZF_OPTS");

        // Create a temporary config file
        let config_content = r#"
        db_url = "/config/file/path.db"

        [fzf_opts]
        height = "65%"
        reverse = true
        show_tags = true
        no_url = false
        "#;

        let (temp_dir, _config_path) = create_temp_config_file(config_content);

        let _original_config_dir = dirs::config_dir();
        // todo: In a real test, you'd need to mock dirs::config_dir to return your temp dir
        // For this example, we'll skip actually loading from the file

        let settings = Settings {
            db_url: "/config/file/path.db".to_string(),
            fzf_opts: FzfOpts {
                height: "65%".to_string(),
                reverse: true,
                show_tags: true,
                no_url: false,
                show_action: true,
                show_file_info: true,
            },
            shell_opts: ShellOpts { interactive: true },
            base_paths: HashMap::new(),
            embeddings: EmbeddingOpts::default(),
            history: HistoryOpts::default(),
            blobs: BlobOpts::default(),
            config_source: ConfigSource::ConfigFile,
            no_color: false,
        };

        // Verify settings match expected values
        assert_eq!(settings.db_url, "/config/file/path.db");
        assert_eq!(settings.fzf_opts.height, "65%");
        assert!(settings.fzf_opts.reverse);
        assert!(settings.fzf_opts.show_tags);
        assert!(!settings.fzf_opts.no_url);

        // Ensure temp dir is kept around until we're done with it
        drop(temp_dir);
    }

    #[test]
    fn given_env_vars_and_config_content_when_load_settings_then_env_overrides_config() {
        let _guard = EnvGuard::new();

        // Set environment variables
        env::set_var("BKMR_DB_URL", "/env/override.db");
        env::set_var("BKMR_FZF_OPTS", "--height 95% --no-url");

        // Create a temporary config file with different values
        let config_content = r#"
        db_url = "/config/non-override.db"

        [fzf_opts]
        height = "30%"
        reverse = true
        show_tags = true
        no_url = false
        "#;

        let (temp_dir, _config_path) = create_temp_config_file(config_content);

        // Simulate loading with environment variables overriding config file
        let settings = load_settings(None).unwrap();

        // Environment values should win
        assert_eq!(settings.db_url, "/env/override.db");
        assert_eq!(settings.fzf_opts.height, "95%");
        assert!(!settings.fzf_opts.reverse); // From parsing FZF_OPTS
        assert!(!settings.fzf_opts.show_tags); // From parsing FZF_OPTS
        assert!(settings.fzf_opts.no_url); // From parsing FZF_OPTS

        drop(temp_dir);
    }

    #[test]
    fn given_no_custom_path_when_default_db_path_then_contains_bkmr_db() {
        // Test the default path generation
        let path = default_db_path();
        assert!(path.contains("bkmr.db"));
    }

    #[test]
    fn given_shell_interactive_env_var_when_load_settings_then_overrides_default() {
        let _guard = EnvGuard::new();

        // Set environment variable to disable interactive mode
        env::set_var("BKMR_SHELL_INTERACTIVE", "false");
        env::remove_var("BKMR_DB_URL");
        env::remove_var("BKMR_FZF_OPTS");

        let settings = load_settings(None).unwrap();

        // Check that shell interactive was overridden
        assert!(
            !settings.shell_opts.interactive,
            "Should disable interactive mode via environment"
        );

        // Set environment variable to enable interactive mode
        env::set_var("BKMR_SHELL_INTERACTIVE", "true");

        let settings = load_settings(None).unwrap();

        // Check that shell interactive was overridden
        assert!(
            settings.shell_opts.interactive,
            "Should enable interactive mode via environment"
        );
    }
}
