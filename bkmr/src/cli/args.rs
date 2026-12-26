// src/cli/args.rs
use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser, Clone)]
#[command(author, version, about, long_about = None)]
#[command(arg_required_else_help = true, disable_help_subcommand = true)]
// Mirrors the table in ERROR_HANDLING.md: exit codes are a contract for scripts and agents.
#[command(after_help = "Exit codes:
  0    success
  1    valid invocation, but the operation failed
  64   usage error: invalid arguments or invalid config file
  65   duplicate name (import-files without --update), skill already installed (skill install)
  130  confirmation declined (delete, backfill --clear, restore --from)")]
/// Knowledge management for humans and agents — bookmarks, snippets, scripts, and semantic search
pub struct Cli {
    /// Sets a custom config file
    #[arg(short, long, value_name = "FILE")]
    pub config: Option<PathBuf>,

    /// Path to database file (overrides BKMR_DB_URL and config.toml)
    #[arg(long = "db", value_name = "FILE", global = true)]
    pub db: Option<PathBuf>,

    /// Turn debugging information on (-d=info, -dd=debug, -ddd=trace)
    #[arg(short, long, action = clap::ArgAction::Count)]
    pub debug: u8,

    #[arg(long = "no-color", help = "Disable colored output", global = true)]
    pub no_color: bool,

    #[arg(
        long = "generate-config",
        help = "bkmr --generate-config > ~/.config/bkmr/config.toml"
    )]
    pub generate_config: bool,

    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Subcommand, Clone)]
pub enum Commands {
    /// Search bookmarks with full-text search and tag filters
    Search {
        /// FTS query (full text search)
        fts_query: Option<String>,

        #[command(flatten)]
        tags: TagFilterArgs,

        #[arg(
            short = 'o',
            long = "descending",
            help = "sort descending (implies --sort modified if no --sort given)"
        )]
        order_desc: bool,

        #[arg(
            short = 'O',
            long = "ascending",
            help = "sort ascending (implies --sort modified if no --sort given)"
        )]
        order_asc: bool,

        #[arg(
            long = "sort",
            help = "sort field: id, title, modified (default: id). Without -o/-O, id/title default ascending, modified defaults descending"
        )]
        sort_field: Option<String>,

        #[arg(long = "np", help = "no prompt")]
        non_interactive: bool,

        #[command(flatten)]
        fzf: FzfArgs,

        #[arg(long = "json", help = "non-interactive mode, output as json")]
        is_json: bool,

        /// With --json: add the images each bookmark references (sha256, mime, base64 data), so
        /// the output is a backup `restore --from` brings back whole
        #[arg(long = "blobs", requires = "is_json")]
        blobs: bool,

        #[arg(short = 'l', long = "limit", help = "limit number of results")]
        limit: Option<i32>,

        #[arg(
            long = "interpolate",
            help = "process template interpolation in search results display (not needed for FZF mode or bookmark actions - they interpolate automatically)"
        )]
        interpolate: bool,

        #[arg(
            long = "shell-stubs",
            help = "output shell function stubs for shell script bookmarks (automatically filters for _shell_ type)"
        )]
        shell_stubs: bool,

        #[arg(
            long = "stdout",
            help = "output the selected bookmark's URL/content to stdout instead of executing (for shell wrapper integration)"
        )]
        stdout: bool,
    },
    /// Search by keywords and by meaning, merged into one ranking
    #[command(name = "hsearch")]
    // Shared --fzf help plus the one difference: the picker keeps the hsearch ranking
    #[command(mut_arg("is_fuzzy", |a| a.help(FZF_HELP.replacen("use fuzzy finder", "use fuzzy finder, keeping the ranking", 1))))]
    HSearch {
        /// Search text; special characters need no quoting (for phrases, AND/OR/NOT or prefix* use `search`)
        query: String,

        #[command(flatten)]
        tags: TagFilterArgs,

        #[arg(
            long = "mode",
            value_enum,
            default_value = "hybrid",
            help = "how to match the search text"
        )]
        mode: HSearchMode,

        #[arg(
            short = 'l',
            long = "limit",
            help = "limit number of results (default: 10)"
        )]
        limit: Option<i32>,

        #[arg(long = "json", help = "output as JSON (includes rrf_score)")]
        is_json: bool,

        #[command(flatten)]
        fzf: FzfArgs,

        #[arg(
            long = "stdout",
            help = "output the selected bookmark's URL/content to stdout instead of executing"
        )]
        stdout: bool,

        #[arg(long = "np", help = "no prompt")]
        non_interactive: bool,
    },
    /// Open bookmark (smart action based on content type)
    Open {
        /// Bookmark IDs (comma-separated) or file path with --file
        ids: String,
        #[arg(long = "no-edit", help = "skip interactive editing for shell scripts")]
        no_edit: bool,
        #[arg(
            long = "file",
            help = "treat ids parameter as file path for direct viewing"
        )]
        file: bool,
        #[arg(
            last = true,
            help = "Arguments to pass to shell scripts (use -- to separate: bkmr open ID -- arg1 arg2)"
        )]
        script_args: Vec<String>,

        #[arg(
            long = "stdout",
            help = "output the bookmark's URL/content to stdout instead of executing"
        )]
        stdout: bool,
    },
    /// Add a bookmark
    Add {
        /// URL/content to store: a web URL, or for other types (see --type) the content itself
        #[arg(value_name = "URL/CONTENT")]
        url: Option<String>,
        /// Tags (comma-separated, no spaces)
        tags: Option<String>,
        #[arg(long = "title", help = "bookmark title")]
        title: Option<String>,
        #[arg(short = 'd', long = "description", help = "bookmark description")]
        desc: Option<String>,
        #[arg(
            long = "no-web",
            help = "do not fetch title and description from the web URL"
        )]
        no_web: bool,
        #[arg(short = 'e', long = "edit", help = "edit the bookmark while adding")]
        edit: bool,
        #[arg(
            short = 't',
            long = "type",
            help = "bookmark type",
            default_value = "uri",
            ignore_case = true,
            // Must match the type mapping in bookmark_commands::add. Listing the values here
            // makes --help show them and rejects typos that would otherwise become URI bookmarks.
            // The long forms are accepted but hidden: md/mem are the documented names.
            value_parser = clap::builder::PossibleValuesParser::new([
                clap::builder::PossibleValue::new("uri"),
                clap::builder::PossibleValue::new("snip"),
                clap::builder::PossibleValue::new("text"),
                clap::builder::PossibleValue::new("shell"),
                clap::builder::PossibleValue::new("md").alias("markdown"),
                clap::builder::PossibleValue::new("env"),
                clap::builder::PossibleValue::new("mem").alias("memory"),
            ])
        )]
        bookmark_type: String,
        #[arg(short = 'c', long = "clone", help = "clone an existing bookmark by ID")]
        clone_id: Option<i32>,
        #[arg(long = "stdin", help = "read URL/content from stdin")]
        stdin: bool,
        #[arg(
            long = "open-with",
            help = "custom command to open this bookmark (replaces default open behavior)"
        )]
        open_with: Option<String>,
        #[arg(
            long = "embed",
            conflicts_with = "no_embed",
            help = "generate embedding for semantic search, overriding [embeddings.policy]"
        )]
        embed: bool,
        #[arg(
            long = "no-embed",
            help = "do not generate embedding for semantic search, overriding [embeddings.policy] unless the type is set to \"always\""
        )]
        no_embed: bool,
    },
    /// Delete bookmarks by ID
    #[command(after_help = "Exit codes:
  0    all bookmarks deleted
  1    an ID was not found or a delete failed; the other IDs are still processed
  64   invalid ID format
  130  confirmation declined or no input on stdin (--yes skips the prompt, except with --force)")]
    Delete {
        /// Bookmark IDs (space- or comma-separated)
        #[arg(required = true, num_args = 1.., value_delimiter = ',')]
        ids: Vec<i32>,
        #[arg(
            short = 'f',
            long = "force",
            help = "permanently remove the bookmark and its history, and traces of deleted text in the database files; also works for an already deleted bookmark. Cannot be restored"
        )]
        force: bool,
        #[arg(
            short = 'y',
            long = "yes",
            conflicts_with = "force",
            help = "do not ask for confirmation, for scripts and agents; the bookmark stays restorable unless its type keeps no history ([history.retention] = 0)"
        )]
        yes: bool,
    },
    /// Show saved old states of bookmarks, newest first
    History {
        /// Bookmark ID (without it: all bookmarks, which finds the ID of a deleted one)
        id: Option<i32>,
        #[arg(
            short = 't',
            long = "type",
            help = "only entries of this bookmark type, e.g. mem to find a deleted memory",
            ignore_case = true,
            // The types of add --type, except uri: a URI bookmark has no type tag to filter by.
            // Mapped like add, in bookmark_commands::system_tag_for_type.
            value_parser = clap::builder::PossibleValuesParser::new([
                clap::builder::PossibleValue::new("snip"),
                clap::builder::PossibleValue::new("text"),
                clap::builder::PossibleValue::new("shell"),
                clap::builder::PossibleValue::new("md").alias("markdown"),
                clap::builder::PossibleValue::new("env"),
                clap::builder::PossibleValue::new("mem").alias("memory"),
            ])
        )]
        bookmark_type: Option<String>,
        #[arg(
            short = 'l',
            long = "limit",
            default_value_t = 20,
            help = "limit number of results"
        )]
        limit: i64,
        #[arg(long = "json", help = "output as JSON")]
        is_json: bool,
        #[arg(
            short = 'p',
            long = "patch",
            requires = "id",
            conflicts_with = "is_json",
            help = "show each change as a unified diff, like git log -p"
        )]
        patch: bool,
    },
    /// Bring back old states from history or from a JSON backup
    ///
    /// Restored bookmarks keep their own ID, also when they were deleted. A backup is the output
    /// of `bkmr search --json`. Entries are matched by ID, so a bookmark whose URL/content
    /// changed is still recognized. Without --ids, every changed or deleted bookmark in the
    /// backup is offered. Bookmarks the backup does not contain are never touched, and nothing
    /// is deleted.
    #[command(after_help = "Examples:
  bkmr restore 42                                  history entry 42
  bkmr search --json > backup.json                 write a backup
  bkmr restore --from backup.json                  show the plan, then ask: [y]es [n]o [s]elect [d]iff
  bkmr restore --from backup.json --ids 12,40      only these bookmarks
  bkmr restore --from backup.json --yes            everything changed or deleted, no prompt
  bkmr restore --from backup.json --dry-run        unified diffs, nothing written
  bkmr restore --from backup.json --dry-run --json the plan as JSON

Exit codes:
  0    restored, or nothing to restore
  1    the backup could not be read, a write failed, or a requested ID was not restorable
       (its URL/content belongs to another bookmark, or a file decides it); others still run
  64   invalid arguments, e.g. an ID that is not in the backup
  130  prompt declined, picker cancelled, or no input on stdin (--yes skips the prompt)")]
    Restore {
        /// History ID, from `bkmr history`
        // Conflicts with every --from-only flag, not only --from: clap waives `requires = "from"`
        // when --from conflicts with an argument that is present, so `restore 5 --ids 1` would pass
        #[arg(
            required_unless_present = "from",
            conflicts_with_all = ["from", "ids", "yes", "is_json"]
        )]
        history_id: Option<i32>,
        #[arg(
            long = "from",
            value_name = "FILE",
            help = "restore changed and deleted bookmarks from a JSON backup (bkmr search --json)"
        )]
        from: Option<String>,
        #[arg(
            long = "ids",
            value_delimiter = ',',
            num_args = 1..,
            requires = "from",
            help = "with --from: only these bookmark IDs (comma-separated)"
        )]
        ids: Vec<i32>,
        #[arg(
            short = 'y',
            long = "yes",
            requires = "from",
            help = "with --from: do not ask, for scripts and agents"
        )]
        yes: bool,
        #[arg(
            long = "dry-run",
            help = "show what the restore would change as a unified diff, without writing"
        )]
        dry_run: bool,
        #[arg(
            long = "json",
            requires_all = ["from", "dry_run"],
            help = "with --from --dry-run: print the plan as JSON"
        )]
        is_json: bool,
    },
    /// Record that bookmarks were checked against reality and still hold
    Verify {
        /// Bookmark IDs (space- or comma-separated)
        #[arg(required = true, num_args = 1.., value_delimiter = ',')]
        ids: Vec<i32>,
    },
    /// Update tags, title, description, URL/content or opener non-interactively
    Update {
        /// Bookmark IDs (space- or comma-separated)
        #[arg(required = true, num_args = 1.., value_delimiter = ',')]
        ids: Vec<i32>,
        #[arg(short = 't', long = "tags", help = "add tags to taglist")]
        tags: Option<String>,
        #[arg(short = 'n', long = "ntags", help = "remove tags from taglist")]
        tags_not: Option<String>,
        #[arg(short = 'f', long = "force", help = "overwrite taglist with tags")]
        force: bool,
        #[arg(long = "title", help = "set bookmark title")]
        title: Option<String>,
        #[arg(short = 'd', long = "description", help = "set bookmark description")]
        description: Option<String>,
        #[arg(
            long = "url",
            value_name = "URL/CONTENT",
            help = "set bookmark URL/content"
        )]
        url: Option<String>,
        #[arg(
            long = "open-with",
            help = "set custom command to open this bookmark (use empty string to clear)"
        )]
        open_with: Option<String>,
        #[arg(
            long = "embed",
            conflicts_with = "no_embed",
            help = "enable embedding for semantic search, overriding [embeddings.policy]"
        )]
        embed: bool,
        #[arg(
            long = "no-embed",
            help = "disable embedding for semantic search, overriding [embeddings.policy] unless the type is set to \"always\""
        )]
        no_embed: bool,
    },
    /// Edit bookmarks interactively in $EDITOR (smart: opens source file for imports)
    Edit {
        /// Bookmark IDs (space- or comma-separated)
        #[arg(required = true, num_args = 1.., value_delimiter = ',')]
        ids: Vec<i32>,
        #[arg(
            long = "force-db",
            help = "for file-imported bookmarks: edit URL/content stored in the database instead of the source file"
        )]
        force_db: bool,
    },
    /// Show bookmark details
    Show {
        /// Bookmark IDs (space- or comma-separated)
        #[arg(required = true, num_args = 1.., value_delimiter = ',')]
        ids: Vec<i32>,
        #[arg(long = "json", help = "output as JSON")]
        is_json: bool,
    },
    /// Open random web links (plain http/https, no custom opener) for serendipitous discovery
    Surprise {
        #[arg(short = 'n', help = "number of URLs to open", default_value_t = 1)]
        n: i32,
    },
    /// List all tags (or show related tags for a given tag)
    Tags {
        /// Show tags related to this tag (omit to list all)
        tag: Option<String>,
    },
    /// Initialize bookmark database
    CreateDb {
        /// pathname to database file (optional, uses config path if not provided)
        #[arg(help = "Path where the database will be created (default: ~/.config/bkmr/bkmr.db)")]
        path: Option<String>,

        #[arg(long, help = "Pre-fill the database with demo entries")]
        pre_fill: bool,
    },
    /// Generate missing embeddings for embeddable bookmarks
    #[command(after_help = "Exit codes:
  0    success, or nothing to do
  1    the operation failed
  130  confirmation declined (--clear)")]
    Backfill {
        #[arg(short = 'd', long = "dry-run", help = "only show what would be done")]
        dry_run: bool,

        #[arg(
            short = 'f',
            long = "force",
            help = "force recompute of all embeddings"
        )]
        force: bool,

        #[arg(
            short = 'p',
            long = "prune",
            conflicts_with = "force",
            help = "only remove vectors of bookmarks that are not embeddable, without embedding anything"
        )]
        prune: bool,

        #[arg(
            long = "clear",
            conflicts_with_all = ["force", "prune", "dry_run"],
            help = "only delete all embeddings and content hashes, after asking, without embedding anything"
        )]
        clear: bool,
    },

    /// Add bookmarks in bulk from a JSON array; existing bookmarks stay as they are
    ///
    /// Made for bulk creation: migrations, seeding a database, agent-generated inserts. Each
    /// entry needs `url` (content), `title`, `description` and `tags` (an array of strings).
    /// Other fields, `id` included, are ignored; every new bookmark gets a new ID.
    ///
    /// Loading is additive and safe to repeat: an entry whose URL/content a bookmark already
    /// has is skipped, and existing bookmarks are never changed. An entry with different
    /// URL/content is a different bookmark and is added. Invalid tags are reported and dropped.
    ///
    /// To bring back changed or deleted bookmarks from a `bkmr search --json` backup, use
    /// `bkmr restore --from FILE`.
    #[command(after_help = "Example file:
  [{\"url\": \"https://example.com\", \"title\": \"Example\", \"description\": \"\", \"tags\": [\"web\"]}]")]
    LoadJson {
        #[arg(help = "JSON file with an array of bookmark objects")]
        path: String,

        #[arg(
            short = 'd',
            long = "dry-run",
            help = "parse the file and count its entries, without touching the database"
        )]
        dry_run: bool,
        #[arg(
            long = "embed",
            conflicts_with = "no_embed",
            help = "generate embeddings for semantic search, overriding [embeddings.policy]"
        )]
        embed: bool,
        #[arg(
            long = "no-embed",
            help = "do not generate embeddings for semantic search, overriding [embeddings.policy] unless a type is set to \"always\""
        )]
        no_embed: bool,
    },

    /// Import files: their content becomes URL/content, the source file is tracked
    ///
    /// Supported file types: .sh (shell scripts), .py (python scripts), .md (markdown files)
    ///
    /// Required frontmatter format (YAML):
    /// ---
    /// name: "Script Name"        # Required: bookmark title
    /// tags: ["tag1", "tag2"]     # Optional: comma-separated tags  
    /// type: "_shell_"            # Optional: content type (_shell_, _md_, _snip_)
    /// ---
    ///
    /// Or hash-style format (for scripts):
    /// #!/bin/bash
    /// # name: Script Name
    /// # tags: tag1, tag2
    /// # type: _shell_
    #[command(after_help = "Exit codes:
  0    import finished
  1    the import failed, e.g. a path does not exist
  64   --base-path names a base path missing from the config
  65   duplicate name and --update not given")]
    ImportFiles {
        /// Directories or files to import
        #[arg(help = "Directories or files to import")]
        paths: Vec<String>,

        #[arg(
            short = 'u',
            long = "update",
            help = "Update existing bookmarks when content differs"
        )]
        update: bool,

        #[arg(
            long = "delete-missing",
            help = "Delete bookmarks whose source files no longer exist"
        )]
        delete_missing: bool,

        #[arg(
            short = 'd',
            long = "dry-run",
            help = "Show what would be done without making changes"
        )]
        dry_run: bool,

        #[arg(
            short = 'v',
            long = "verbose",
            help = "Show detailed information about skipped files and validation issues"
        )]
        verbose: bool,

        #[arg(
            long = "base-path",
            help = "Base path variable name from config (e.g., SCRIPTS_HOME). Paths must be relative to the base path location."
        )]
        base_path: Option<String>,
        #[arg(
            long = "embed",
            conflicts_with = "no_embed",
            help = "generate embeddings for new files, overriding [embeddings.policy]; existing bookmarks keep their setting"
        )]
        embed: bool,
        #[arg(
            long = "no-embed",
            help = "do not generate embeddings for new files, overriding [embeddings.policy] unless a type is set to \"always\"; existing bookmarks keep their setting"
        )]
        no_embed: bool,
    },

    /// Show program information and configuration details
    Info {
        #[arg(short = 's', long = "schema", help = "Show database schema")]
        show_schema: bool,
    },
    /// Generate shell completions for bash, zsh, fish, or nushell
    Completion {
        /// Shell to generate completions for (bash, zsh, fish, nushell)
        shell: String,
    },
    /// Start LSP server for editor snippet completion (VS Code, Neovim, IntelliJ)
    Lsp {
        /// Disable bkmr template interpolation (serve raw templates instead of processed content)
        #[arg(long, help = "Disable bkmr template interpolation")]
        no_interpolation: bool,
    },
    /// Manage the bkmr-memory agent skill that teaches agents to use bkmr as memory
    Skill {
        #[command(subcommand)]
        command: SkillCommands,
    },
    /// Store, read and list images that markdown notes reference as bkmr-blob:<sha256>
    Blob {
        #[command(subcommand)]
        command: BlobCommands,
    },
}

#[derive(Subcommand, Clone)]
pub enum BlobCommands {
    /// Store an image and print its reference, bkmr-blob:<sha256>, as the only line on stdout
    #[command(after_help = "Examples:
  ref=$(bkmr blob put shot.webp)
  bkmr add \"![screenshot]($ref)\" screenshot --title 'ALB 404' -t md --no-web

Accepts PNG, JPEG, GIF and WebP up to [blobs] max_size in config.toml (default 65536 bytes).
Storing the same bytes again prints the same reference.

Exit codes:
  0    image stored, reference printed
  1    not an accepted image, too large, or the file could not be read
  64   invalid arguments")]
    Put {
        /// Image file to store, or - to read it from stdin
        source: String,
    },
    /// Write a stored image's bytes to stdout, unchanged
    #[command(after_help = "Examples:
  bkmr blob get bkmr-blob:<sha256> > shot.webp
  bkmr blob get <sha256> > shot.webp

Exit codes:
  0    bytes written
  1    no image stored under the sha, or the argument is no sha
  64   invalid arguments")]
    Get {
        /// The sha256 (64 lower-case hex), bare or as bkmr-blob:<sha256>
        sha: String,
    },
    /// List the stored images with their size, largest first
    #[command(after_help = "One line per image, tab-separated, no header:
  bytes, MIME type, time stored (UTC), sha256

bytes is the size of the image file, the number [blobs] max_size limits. bkmr info shows the
totals.

Examples:
  bkmr blob list | head -5                             # the five largest
  bkmr search \"$(bkmr blob list | head -1 | cut -f4)\"   # the notes showing the largest

Exit codes:
  0    images listed, or none stored
  1    the database could not be read
  64   invalid arguments")]
    List,
}

#[derive(Subcommand, Clone)]
pub enum SkillCommands {
    /// Install the bkmr-memory skill into DIR/bkmr-memory, matching this binary's version
    #[command(after_help = "Examples:
  bkmr skill install ~/.claude/skills    # Claude Code
  bkmr skill install ~/.agents/skills    # agents reading the shared .agents directory

Exit codes:
  0    skill installed
  1    the skill could not be written
  64   invalid arguments
  65   DIR/bkmr-memory already exists; --force replaces it")]
    Install {
        /// Skills directory of the agent; created if missing. `~` and `$VAR` are expanded
        dir: PathBuf,
        /// Replace an existing DIR/bkmr-memory; a symlink is replaced, its target is left alone.
        /// A real directory is deleted, also inside a repo checkout
        #[arg(short = 'f', long = "force")]
        force: bool,
    },
}

/// Tag filters shared by `search` and `hsearch`, so both accept the same flags.
/// Each `*-prefix` flag is merged with its plain flag: a shell wrapper fixes the prefix
/// (e.g. `--Ntags-prefix _imported_`) and the caller can still pass the plain flag.
#[derive(clap::Args, Clone, Debug, Default)]
pub struct TagFilterArgs {
    #[arg(
        short = 'e',
        long = "exact",
        help = "must have exactly these tags, no others (comma-separated)"
    )]
    pub tags_exact: Option<String>,

    #[arg(long = "exact-prefix", help = "prefix tags combined with --exact")]
    pub tags_exact_prefix: Option<String>,

    #[arg(
        short = 't',
        long = "tags",
        help = "must have ALL these tags (comma-separated)"
    )]
    pub tags_all: Option<String>,

    #[arg(long = "tags-prefix", help = "prefix tags combined with --tags")]
    pub tags_all_prefix: Option<String>,

    #[arg(
        short = 'T',
        long = "Tags",
        help = "exclude if has ALL these tags (comma-separated)"
    )]
    pub tags_all_not: Option<String>,

    #[arg(long = "Tags-prefix", help = "prefix tags combined with --Tags")]
    pub tags_all_not_prefix: Option<String>,

    #[arg(
        short = 'n',
        long = "ntags",
        help = "must have ANY of these tags (comma-separated)"
    )]
    pub tags_any: Option<String>,

    #[arg(long = "ntags-prefix", help = "prefix tags combined with --ntags")]
    pub tags_any_prefix: Option<String>,

    #[arg(
        short = 'N',
        long = "Ntags",
        help = "exclude if has ANY of these tags (comma-separated)"
    )]
    pub tags_any_not: Option<String>,

    #[arg(long = "Ntags-prefix", help = "prefix tags combined with --Ntags")]
    pub tags_any_not_prefix: Option<String>,
}

/// Fuzzy finder flags shared by `search` and `hsearch`.
#[derive(clap::Args, Clone, Debug, Default)]
pub struct FzfArgs {
    #[arg(
        long = "fzf",
        help = FZF_HELP
    )]
    pub is_fuzzy: bool,

    #[arg(
        long = "fzf-style",
        help = "fuzzy finder style",
        value_parser = ["classic", "enhanced"],
        default_value = "classic"
    )]
    pub fzf_style: Option<String>,
}

const FZF_HELP: &str = "use fuzzy finder: [CTRL-O: copy to clipboard (shell scripts: copy 'bkmr open --no-edit <id> --' command), CTRL-E: edit, CTRL-D: delete, CTRL-A: clone, CTRL-P: show details, ENTER: open]";

/// `hsearch --mode` values. The doc comments are the per-value help; exact mode is not a phrase
/// or literal match, which its name suggests, so its help spells out what it does.
// Mirrors domain SearchMode instead of deriving clap's ValueEnum there, because the
// domain layer has no external dependencies. The exhaustive `From` keeps both in step.
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum HSearchMode {
    /// Keyword matches plus the bookmarks closest in meaning, even if they share no words,
    /// merged into one ranking. Closeness has no cutoff, so results can be loosely related.
    /// Without embeddings, keyword matches only
    Hybrid,
    /// Keyword matches only: all words must occur, in any order, in title, URL/content,
    /// description or tags. Ignores case, punctuation and word endings (deploying finds deploy).
    /// Not a phrase match. Needs no embedding model
    Exact,
    /// Only the bookmarks closest in meaning, ranked by similarity (1 = same meaning); the words
    /// themselves play no role. Needs embeddings: run `bkmr backfill` first
    Semantic,
}

impl From<HSearchMode> for crate::domain::search::SearchMode {
    fn from(mode: HSearchMode) -> Self {
        match mode {
            HSearchMode::Hybrid => Self::Hybrid,
            HSearchMode::Exact => Self::Exact,
            HSearchMode::Semantic => Self::Semantic,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn given_no_color_before_subcommand_when_parsing_then_flag_is_set() {
        let cli = Cli::try_parse_from(["bkmr", "--no-color", "search"]).unwrap();
        assert!(cli.no_color);
    }

    #[test]
    fn given_no_color_after_subcommand_when_parsing_then_flag_is_set() {
        // Regression: as a global flag, --no-color must be accepted in the
        // `bkmr search --no-color` position too (see issue #73).
        let cli = Cli::try_parse_from(["bkmr", "search", "--no-color"]).unwrap();
        assert!(cli.no_color);
    }

    #[test]
    fn given_skill_install_with_dir_when_parsing_then_dir_is_set_and_force_is_off() {
        let cli = Cli::try_parse_from(["bkmr", "skill", "install", "/tmp/skills"]).unwrap();
        match cli.command {
            Some(Commands::Skill {
                command: SkillCommands::Install { dir, force },
            }) => {
                assert_eq!(dir, PathBuf::from("/tmp/skills"));
                assert!(!force);
            }
            _ => panic!("expected skill install"),
        }
    }

    #[test]
    fn given_skill_install_with_force_when_parsing_then_force_is_on() {
        let cli = Cli::try_parse_from(["bkmr", "skill", "install", "--force", "d"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Skill {
                command: SkillCommands::Install { force: true, .. }
            })
        ));
    }

    #[test]
    fn given_skill_install_without_dir_when_parsing_then_rejected() {
        assert!(Cli::try_parse_from(["bkmr", "skill", "install"]).is_err());
    }

    #[test]
    fn given_no_no_color_flag_when_parsing_then_flag_is_unset() {
        let cli = Cli::try_parse_from(["bkmr", "search"]).unwrap();
        assert!(!cli.no_color);
    }

    fn parsed_add_type(args: &[&str]) -> Result<String, clap::Error> {
        let cli = Cli::try_parse_from(args)?;
        match cli.command {
            Some(Commands::Add { bookmark_type, .. }) => Ok(bookmark_type),
            _ => panic!("expected the add subcommand"),
        }
    }

    #[test]
    fn given_add_help_when_rendered_then_lists_mem_type() {
        let help = Cli::try_parse_from(["bkmr", "add", "--help"])
            .err()
            .expect("--help exits through clap's error path")
            .to_string();

        assert!(
            help.contains("mem"),
            "add --help must list the mem type:\n{help}"
        );
    }

    #[test]
    fn given_every_supported_type_when_add_then_parses() {
        for t in ["uri", "snip", "text", "shell", "md", "env", "mem"] {
            assert_eq!(parsed_add_type(&["bkmr", "add", "x", "-t", t]).unwrap(), t);
        }
    }

    #[test]
    fn given_long_type_alias_when_add_then_accepted() {
        // clap passes the alias through as typed; bookmark_commands::add maps both forms.
        assert!(parsed_add_type(&["bkmr", "add", "x", "-t", "markdown"]).is_ok());
        assert!(parsed_add_type(&["bkmr", "add", "x", "-t", "memory"]).is_ok());
    }

    #[test]
    fn given_add_help_when_rendered_then_hides_long_type_aliases() {
        let help = Cli::try_parse_from(["bkmr", "add", "--help"])
            .err()
            .expect("--help exits through clap's error path")
            .to_string();

        // clap wraps long help lines, so compare with whitespace collapsed.
        let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            help.contains("possible values: uri, snip, text, shell, md, env, mem]"),
            "{help}"
        );
        assert!(
            !help.contains("markdown") && !help.contains("memory"),
            "{help}"
        );
    }

    #[test]
    fn given_hsearch_help_when_rendered_then_explains_modes_without_engine_jargon() {
        let help = Cli::try_parse_from(["bkmr", "hsearch", "--help"])
            .err()
            .expect("--help exits through clap's error path")
            .to_string();

        // clap wraps long help lines, so compare with whitespace collapsed.
        let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(!help.contains("FTS"), "{help}");
        assert!(!help.contains("RRF"), "{help}");
        assert!(help.contains("- hybrid:"), "{help}");
        assert!(help.contains("- exact:"), "{help}");
        assert!(help.contains("- semantic:"), "{help}");
        assert!(help.contains("default: 10"), "{help}");
    }

    #[test]
    fn given_sem_search_when_parsing_then_rejected() {
        // Replaced by `hsearch --mode semantic`
        assert!(Cli::try_parse_from(["bkmr", "sem-search", "q"]).is_err());
    }

    #[test]
    fn given_semantic_mode_when_hsearch_then_parses() {
        let cli = Cli::try_parse_from(["bkmr", "hsearch", "x", "--mode", "semantic"])
            .expect("semantic is a valid mode");

        assert!(matches!(
            cli.command,
            Some(Commands::HSearch {
                mode: HSearchMode::Semantic,
                ..
            })
        ));
    }

    #[test]
    fn given_fzf_style_when_hsearch_then_parses() {
        let cli = Cli::try_parse_from(["bkmr", "hsearch", "x", "--fzf", "--fzf-style", "enhanced"])
            .expect("--fzf-style is accepted like in search");

        match cli.command {
            Some(Commands::HSearch { fzf, .. }) => {
                assert_eq!(fzf.fzf_style.as_deref(), Some("enhanced"))
            }
            _ => panic!("expected hsearch"),
        }
    }

    #[test]
    fn given_hsearch_help_when_rendered_then_fzf_says_it_keeps_the_ranking() {
        let hsearch = rendered_help(&["bkmr", "hsearch", "--help"]);
        let search = rendered_help(&["bkmr", "search", "--help"]);

        assert!(hsearch.contains("keeping the ranking"), "{hsearch}");
        assert!(!search.contains("keeping the ranking"), "{search}");
    }

    #[test]
    fn given_unknown_fzf_style_when_search_or_hsearch_then_rejected() {
        // A typo must not silently fall back to the classic picker
        for cmd in ["search", "hsearch"] {
            let result = Cli::try_parse_from(["bkmr", cmd, "x", "--fzf", "--fzf-style", "enhaced"]);

            assert!(result.is_err(), "{cmd} accepted an unknown --fzf-style");
        }
    }

    #[test]
    fn given_no_fzf_style_when_hsearch_then_defaults_to_classic() {
        let cli = Cli::try_parse_from(["bkmr", "hsearch", "x"]).unwrap();

        match cli.command {
            Some(Commands::HSearch { fzf, .. }) => {
                assert_eq!(fzf.fzf_style.as_deref(), Some("classic"))
            }
            _ => panic!("expected hsearch"),
        }
    }

    #[test]
    fn given_tag_flag_and_its_prefix_when_hsearch_then_both_are_kept() {
        // A shell wrapper fixes the prefix, so the caller can still pass the plain flag
        let cli = Cli::try_parse_from([
            "bkmr",
            "hsearch",
            "x",
            "--exact-prefix",
            "e1",
            "--tags-prefix",
            "a1",
            "--Tags-prefix",
            "an1",
            "--ntags-prefix",
            "o1",
            "--Ntags-prefix",
            "_imported_",
            "-N",
            "draft",
        ])
        .expect("all prefix flags are accepted like in search");

        match cli.command {
            Some(Commands::HSearch { tags, .. }) => {
                assert_eq!(tags.tags_exact_prefix.as_deref(), Some("e1"));
                assert_eq!(tags.tags_all_prefix.as_deref(), Some("a1"));
                assert_eq!(tags.tags_all_not_prefix.as_deref(), Some("an1"));
                assert_eq!(tags.tags_any_prefix.as_deref(), Some("o1"));
                assert_eq!(tags.tags_any_not.as_deref(), Some("draft"));
                assert_eq!(tags.tags_any_not_prefix.as_deref(), Some("_imported_"));
            }
            _ => panic!("expected hsearch"),
        }
    }

    #[test]
    fn given_hsearch_and_search_help_when_rendered_then_fzf_documents_the_same_keys() {
        let hsearch = rendered_help(&["bkmr", "hsearch", "--help"]);
        let search = rendered_help(&["bkmr", "search", "--help"]);

        for key in ["CTRL-O", "CTRL-E", "CTRL-D", "CTRL-A", "CTRL-P"] {
            assert!(search.contains(key), "search: {search}");
            assert!(hsearch.contains(key), "hsearch: {hsearch}");
        }
    }

    #[test]
    fn given_no_mode_when_hsearch_then_defaults_to_hybrid() {
        let cli = Cli::try_parse_from(["bkmr", "hsearch", "x"]).unwrap();

        assert!(matches!(
            cli.command,
            Some(Commands::HSearch {
                mode: HSearchMode::Hybrid,
                ..
            })
        ));
    }

    #[test]
    fn given_each_mode_flag_when_mapped_then_becomes_the_same_search_mode() {
        use crate::domain::search::SearchMode;

        assert_eq!(SearchMode::from(HSearchMode::Hybrid), SearchMode::Hybrid);
        assert_eq!(SearchMode::from(HSearchMode::Exact), SearchMode::Exact);
        assert_eq!(
            SearchMode::from(HSearchMode::Semantic),
            SearchMode::Semantic
        );
    }

    fn rendered_help(args: &[&str]) -> String {
        let help = Cli::try_parse_from(args)
            .err()
            .expect("--help exits through clap's error path")
            .to_string();
        // clap wraps long help lines, so compare with whitespace collapsed.
        help.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn given_top_level_help_when_rendered_then_lists_every_exit_code() {
        for flag in ["-h", "--help"] {
            let help = rendered_help(&["bkmr", flag]);

            assert!(help.contains("Exit codes:"), "{help}");
            for code in ["0 success", "1 ", "64 ", "65 ", "130 "] {
                assert!(help.contains(code), "missing exit code {code:?}:\n{help}");
            }
        }
    }

    #[test]
    fn given_delete_help_when_rendered_then_lists_cancel_exit_code() {
        let help = rendered_help(&["bkmr", "delete", "--help"]);

        assert!(help.contains("Exit codes:"), "{help}");
        assert!(help.contains("130 "), "{help}");
    }

    #[test]
    fn given_backfill_help_when_rendered_then_lists_cancel_exit_code() {
        let help = rendered_help(&["bkmr", "backfill", "--help"]);

        assert!(help.contains("Exit codes:"), "{help}");
        assert!(help.contains("130 "), "{help}");
    }

    #[test]
    fn given_clear_embeddings_when_parsing_then_rejected() {
        // Replaced by `backfill --clear`
        assert!(Cli::try_parse_from(["bkmr", "clear-embeddings"]).is_err());
    }

    #[test]
    fn given_top_level_help_when_rendered_then_names_backfill_clear_for_cancel() {
        let help = rendered_help(&["bkmr", "--help"]);

        assert!(help.contains("backfill --clear"), "{help}");
        assert!(!help.contains("clear-embeddings"), "{help}");
    }

    #[test]
    fn given_import_files_help_when_rendered_then_lists_duplicate_exit_code() {
        let help = rendered_help(&["bkmr", "import-files", "--help"]);

        assert!(help.contains("Exit codes:"), "{help}");
        assert!(help.contains("65 "), "{help}");
    }

    #[test]
    fn given_misspelled_mode_when_hsearch_then_rejected_instead_of_becoming_hybrid() {
        let result = Cli::try_parse_from(["bkmr", "hsearch", "x", "--mode", "exakt"]);

        assert!(result.is_err());
    }

    #[test]
    fn given_uppercase_type_when_add_then_parses_case_insensitively() {
        // The type match lowercases its input, so `-t MD` has always worked.
        assert!(parsed_add_type(&["bkmr", "add", "x", "-t", "MD"]).is_ok());
    }

    #[test]
    fn given_misspelled_type_when_add_then_rejected_instead_of_becoming_uri() {
        let err = parsed_add_type(&["bkmr", "add", "x", "-t", "memo"]).unwrap_err();

        assert_eq!(err.kind(), clap::error::ErrorKind::InvalidValue);
    }

    #[test]
    fn given_word_without_subcommand_when_parsing_then_rejected() {
        let result = Cli::try_parse_from(["bkmr", "foo"]);

        assert!(result.is_err());
    }

    #[test]
    fn given_top_level_help_when_rendered_then_has_no_name_argument() {
        let help = rendered_help(&["bkmr", "--help"]);

        assert!(!help.contains("[NAME]"), "{help}");
    }

    #[test]
    fn given_embeddable_flag_when_search_then_rejected() {
        // Removed: it filtered after --limit, and `search --json` reports embeddable anyway
        let err = Cli::try_parse_from(["bkmr", "search", "--embeddable"])
            .err()
            .expect("--embeddable must be rejected");

        assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument);
    }

    #[test]
    fn given_no_type_when_add_then_defaults_to_uri() {
        assert_eq!(parsed_add_type(&["bkmr", "add", "x"]).unwrap(), "uri");
    }
}
