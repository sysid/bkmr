// src/cli/fzf.rs

use crate::cli::display::lookup_embedded_ids;
use std::borrow::Cow;
use std::io::Write;

use crate::cli::bookmark_commands;
use crate::cli::error::CliResult;
use crate::cli::process::{
    clone_bookmark, copy_bookmark_url_to_clipboard, copy_url_to_clipboard, delete_bookmarks,
    edit_bookmarks, execute_bookmark_default_action,
};
use crate::domain::bookmark::Bookmark;
use crate::domain::system_tag::SystemTag;
use crate::infrastructure::di::ServiceContainer;
use crate::util::helper::{format_file_path, format_mtime};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use crossterm::style::Stylize;
use crossterm::{
    execute,
    terminal::{Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use skim::{prelude::*, DisplayContext, ItemPreview, PreviewContext, Skim, SkimItem};
use tracing::{debug, instrument};

/// Unified skim item for both classic and enhanced display styles.
/// The difference between styles is in how `display_text` and `preview_text`
/// are constructed at creation time.
#[derive(Clone)]
struct FzfBookmarkItem {
    bookmark: Bookmark,
    display_text: String,
    preview_text: String,
    /// Pre-parsed segments for colored display (start, end, color)
    color_segments: Vec<(usize, usize, Color)>,
}

impl FzfBookmarkItem {
    fn new_classic(
        bookmark: &Bookmark,
        max_id_width: usize,
        action_description: &str,
        settings: &crate::config::Settings,
    ) -> Self {
        let (display_text, color_segments) =
            classic_display(bookmark, max_id_width, action_description, settings);
        let preview_text = create_bookmark_preview_text(bookmark, action_description);

        Self {
            bookmark: bookmark.clone(),
            display_text,
            preview_text,
            color_segments,
        }
    }

    fn new_enhanced(
        bookmark: &Bookmark,
        max_id_width: usize,
        action_description: &str,
        services: &ServiceContainer,
        show_action: bool,
    ) -> Self {
        let id = bookmark.id.unwrap_or(0);
        let display_text = format!("{:>width$}: {}", id, bookmark.title, width = max_id_width);
        let preview_text =
            create_enhanced_preview(bookmark, action_description, services, show_action);

        Self {
            bookmark: bookmark.clone(),
            display_text,
            preview_text,
            color_segments: Vec::new(), // Enhanced style uses plain text display
        }
    }
}

impl SkimItem for FzfBookmarkItem {
    fn text(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.display_text)
    }

    fn display(&self, context: DisplayContext) -> Line<'_> {
        if self.color_segments.is_empty() {
            // Enhanced style: use default highlighting
            return context.to_line(self.text());
        }

        // Classic style: apply color segments
        let text = &self.display_text;
        let mut spans = Vec::new();
        let mut pos = 0;

        for &(start, end, color) in &self.color_segments {
            let start = start.min(text.len());
            let end = end.min(text.len());
            if start > pos {
                spans.push(Span::raw(&text[pos..start]));
            }
            if start < end {
                spans.push(Span::styled(&text[start..end], Style::default().fg(color)));
            }
            pos = end;
        }
        if pos < text.len() {
            spans.push(Span::raw(&text[pos..]));
        }

        Line::from(spans)
    }

    fn preview(&self, context: PreviewContext) -> ItemPreview {
        // When the query can't possibly match this item, return empty preview.
        // This handles the race where RunPreview fires before the async matcher
        // finishes: the stale selected item gets an empty preview instead of
        // showing outdated content.  Returning AnsiText("") goes through skim's
        // first preview branch which sends PreviewReady → needs_render, ensuring
        // the cleared preview is actually painted (unlike preview_fn which doesn't
        // trigger a re-render).
        let query = context.query;
        if !query.is_empty() && !query_may_match(query, &self.display_text) {
            return ItemPreview::AnsiText(String::new());
        }
        ItemPreview::AnsiText(self.preview_text.clone())
    }

    fn output(&self) -> Cow<'_, str> {
        Cow::Owned(self.bookmark.id.unwrap_or(0).to_string())
    }
}

/// Whether skim could match `query` against `text`. Only a plain fuzzy query can be checked
/// here: skim matches space-separated terms in any order and reads `!`, `^`, `$`, `'` and `|`
/// as operators, so such a query may match even when it is no subsequence.
fn query_may_match(query: &str, text: &str) -> bool {
    query.contains([' ', '!', '^', '$', '\'', '|']) || is_fuzzy_subsequence(query, text)
}

/// Check if `query` is a case-insensitive subsequence of `text`.
/// Skim's default fuzzy matcher requires query chars to appear in order in the
/// item text, so this is the correct predicate for "could this item match?".
fn is_fuzzy_subsequence(query: &str, text: &str) -> bool {
    let mut text_chars = text.chars().flat_map(|c| c.to_lowercase());
    for qc in query.chars().flat_map(|c| c.to_lowercase()) {
        loop {
            match text_chars.next() {
                Some(tc) if tc == qc => break,
                Some(_) => continue,
                None => return false,
            }
        }
    }
    true
}

/// The classic picker line and its coloured segments (start, end, color), in order. Each
/// segment is recorded while its field is appended: searching the finished line for `<` or `[`
/// finds them inside titles and content too.
fn classic_display(
    bookmark: &Bookmark,
    max_id_width: usize,
    action_description: &str,
    settings: &crate::config::Settings,
) -> (String, Vec<(usize, usize, Color)>) {
    let fzf_opts = &settings.fzf_opts;
    let mut text = format!(
        "{:>width$}: ",
        bookmark.id.unwrap_or(0),
        width = max_id_width
    );
    let mut segments = Vec::new();
    let mut push = |text: &mut String, field: &str, color: Option<Color>| {
        let start = text.len();
        text.push_str(field);
        if let Some(color) = color {
            segments.push((start, text.len(), color));
        }
    };

    push(&mut text, &bookmark.title, Some(Color::Green));
    if !fzf_opts.no_url {
        text.push(' ');
        push(
            &mut text,
            &format!("<{}>", bookmark.url),
            Some(Color::Yellow),
        );
    }
    if fzf_opts.show_action {
        text.push(' ');
        push(
            &mut text,
            &format!("({})", action_description),
            Some(Color::Cyan),
        );
    }
    if fzf_opts.show_tags {
        let tags = bookmark.formatted_tags();
        let color = (!bookmark.tags.is_empty()).then_some(Color::Magenta);
        text.push(' ');
        push(&mut text, &format!("[{}]", tags.trim_matches(',')), color);
    }
    if fzf_opts.show_file_info {
        if let (Some(file_path), Some(file_mtime)) = (&bookmark.file_path, bookmark.file_mtime) {
            text.push('\n');
            text.push_str(&" ".repeat(max_id_width + 2));
            let file_info = format!(
                "📁 {} ({})",
                format_file_path(file_path, 120),
                format_mtime(file_mtime)
            );
            push(&mut text, &file_info, Some(Color::DarkGray));
        }
    }

    (text, segments)
}

/// Create preview text for a bookmark
fn create_bookmark_preview_text(bookmark: &Bookmark, action_description: &str) -> String {
    let mut preview_text = format!(
        "ID: {}\nTitle: {}\nURL/Content: {}\nDescription: {}\nTags: {}\nAccess Count: {}\nDefault Action: {}",
        bookmark.id.unwrap_or(0),
        bookmark.title,
        bookmark.url,
        bookmark.description,
        bookmark.formatted_tags().trim_matches(','),
        bookmark.access_count,
        action_description
    );

    if let (Some(file_path), Some(file_mtime)) = (&bookmark.file_path, bookmark.file_mtime) {
        let formatted_path = format_file_path(file_path, 120);
        let formatted_time = format_mtime(file_mtime);
        preview_text.push_str(&format!(
            "\n\nSource: {} ({})",
            formatted_path, formatted_time
        ));
    }

    format!("{}\n{}", "Bookmark Details:".bold(), preview_text)
}

/// Create enhanced preview text with ANSI colors
fn create_enhanced_preview(
    bookmark: &Bookmark,
    action_description: &str,
    services: &ServiceContainer,
    show_action: bool,
) -> String {
    // Render template variables in URL if present
    let rendered_url = if bookmark.url.contains("{{") || bookmark.url.contains("{%") {
        services
            .interpolation_service
            .render_bookmark_url(bookmark)
            .unwrap_or_else(|_| bookmark.url.clone())
    } else {
        bookmark.url.clone()
    };

    let tags_str = bookmark
        .formatted_tags()
        .replace(',', " ")
        .trim()
        .to_string();

    let mut preview = format!(
        "{}: {}\n\n{}:\n{}\n\n{}:\n{}",
        "Title".green().bold(),
        bookmark.title,
        "Description".yellow().bold(),
        if bookmark.description.is_empty() {
            "No description"
        } else {
            &bookmark.description
        },
        "URL/Content".cyan().bold(),
        rendered_url,
    );

    if show_action {
        preview.push_str(&format!(
            "\n\n{}: {}",
            "Default Action".magenta().bold(),
            action_description
        ));
    }

    if !tags_str.is_empty() {
        preview.push_str(&format!("\n\n{}: {}", "Tags".blue().bold(), tags_str));
    }

    if let (Some(file_path), Some(file_mtime)) = (&bookmark.file_path, &bookmark.file_mtime) {
        let formatted_path = format_file_path(file_path, 120);
        let formatted_time = format_mtime(*file_mtime);
        preview.push_str(&format!(
            "\n\n{}: {} ({})",
            "Source File".dark_grey().bold(),
            formatted_path,
            formatted_time
        ));
    }

    preview
}

/// Extract selected bookmarks from skim output
fn get_selected_bookmarks(output: &SkimOutput, bookmarks: &[Bookmark]) -> Vec<Bookmark> {
    let selected_ids: Vec<i32> = output
        .selected_items
        .iter()
        .filter_map(|matched| {
            let id_str = matched.item.output();
            id_str.parse::<i32>().ok()
        })
        .collect();

    let selected: Vec<Bookmark> = bookmarks
        .iter()
        .filter(|b| b.id.is_some() && selected_ids.contains(&b.id.unwrap()))
        .cloned()
        .collect();

    if !selected.is_empty() {
        eprintln!("Selected bookmarks:");
        for bookmark in &selected {
            eprintln!(" - {}: {}", bookmark.id.unwrap_or(0), bookmark.title);
        }
    }

    debug!("Selected {} bookmarks", selected.len());
    selected
}

/// Skim options for the bookmark picker.
///
/// `keep_order` stops skim from re-sorting by match score while the user types, so a ranked
/// list (hsearch) keeps its order and typing only filters it.
fn skim_options(style: &str, keep_order: bool, fzf_opts: &crate::config::FzfOpts) -> SkimOptions {
    let mut options = SkimOptions::default();
    options.height = fzf_opts.height.clone();
    options.reverse = fzf_opts.reverse;
    options.multi = false;
    options.ansi = true;
    options.query = Some("".to_string());
    options.no_sort = keep_order;

    if style == "enhanced" {
        options.preview = Some("".to_string());
        options.preview_window = "right:70%:wrap".into();
    }

    options.bind = vec![
        "ctrl-a:accept".to_string(),
        "ctrl-o:accept".to_string(),
        "ctrl-y:accept".to_string(),
        "ctrl-e:accept".to_string(),
        "ctrl-d:accept".to_string(),
        "ctrl-p:accept".to_string(),
        "enter:accept".to_string(),
        "esc:abort".to_string(),
    ];

    // Finalize options (processes bind strings into keymap, applies defaults)
    options.build()
}

/// Processes bookmarks using the fzf-like selector interface
#[instrument(skip(bookmarks), level = "debug")]
pub fn fzf_process(
    bookmarks: &[Bookmark],
    style: &str,
    keep_order: bool,
    services: &ServiceContainer,
    settings: &crate::config::Settings,
    stdout: bool,
) -> CliResult<()> {
    if bookmarks.is_empty() {
        eprintln!("No bookmarks to display");
        return Ok(());
    }

    // Bookmarks arrive pre-sorted by the query layer
    let max_id_width = bookmarks
        .iter()
        .map(|b| b.id.unwrap_or(0).to_string().len())
        .max()
        .unwrap_or(0);

    let fzf_opts = &settings.fzf_opts;
    let options = skim_options(style, keep_order, fzf_opts);

    // Build items based on style
    let items: Vec<FzfBookmarkItem> = bookmarks
        .iter()
        .map(|bookmark| {
            let base_description = services
                .action_service
                .get_default_action_description(bookmark);
            let action_description = bookmark_commands::format_action_description(
                base_description,
                bookmark.opener.as_ref(),
            );

            if style == "enhanced" {
                FzfBookmarkItem::new_enhanced(
                    bookmark,
                    max_id_width,
                    &action_description,
                    services,
                    fzf_opts.show_action,
                )
            } else {
                FzfBookmarkItem::new_classic(bookmark, max_id_width, &action_description, settings)
            }
        })
        .collect();

    // Alternate screen for non-fullscreen, non-stdout mode
    let use_alternate_screen = !stdout && fzf_opts.height != "100%" && fzf_opts.height != "100";
    if use_alternate_screen {
        execute!(std::io::stdout(), EnterAlternateScreen)?;
    }

    let skim_output = Skim::run_with(options, Some(closed_item_receiver(items)))
        .map_err(|e| crate::cli::error::CliError::CommandFailed(format!("Skim failed: {}", e)));

    if use_alternate_screen {
        execute!(std::io::stdout(), LeaveAlternateScreen)?;
    }

    let output = match skim_output {
        Ok(output) => output,
        Err(e) => {
            reset_terminal_state(stdout);
            return Err(e);
        }
    };

    debug!("Final key: {:?}", output.final_key);

    if output.is_abort {
        debug!("Selection aborted");
        reset_terminal_state(stdout);
        return Ok(());
    }

    let selected_bookmarks = get_selected_bookmarks(&output, bookmarks);

    if selected_bookmarks.is_empty() {
        debug!("No bookmarks selected");
        return Ok(());
    }

    // Separates the action's output from the picker on the terminal. On stderr, so that
    // `x=$(bkmr search --fzf --stdout)` captures the content alone.
    eprintln!();

    handle_final_key(
        output.final_key,
        &selected_bookmarks,
        stdout,
        services,
        settings,
    )?;

    reset_terminal_state(stdout);

    Ok(())
}

/// Runs what the key that closed the picker asks for on the selected bookmarks.
fn handle_final_key(
    key: KeyEvent,
    selected_bookmarks: &[Bookmark],
    stdout: bool,
    services: &ServiceContainer,
    settings: &crate::config::Settings,
) -> CliResult<()> {
    let ids: Vec<i32> = selected_bookmarks.iter().filter_map(|bm| bm.id).collect();
    debug!("Selected bookmark IDs: {:?}", ids);

    match (key.code, key.modifiers) {
        (KeyCode::Enter, _) => {
            if stdout {
                for bookmark in selected_bookmarks {
                    services.action_service.record_access(bookmark);
                    let content = services
                        .interpolation_service
                        .render_bookmark_url(bookmark)
                        .map_err(|e| {
                            crate::cli::error::CliError::CommandFailed(format!(
                                "Failed to render content: {}",
                                e
                            ))
                        })?;
                    println!("{}", content);
                }
            } else {
                for bookmark in selected_bookmarks {
                    execute_bookmark_default_action(bookmark, services.action_service.clone())?;
                }
            }
        }
        (KeyCode::Char('y'), m) | (KeyCode::Char('o'), m) if m.contains(KeyModifiers::CONTROL) => {
            if let Some(bookmark) = selected_bookmarks.first() {
                let is_shell_script = bookmark
                    .tags
                    .iter()
                    .any(|tag| tag.is_system_tag_of(SystemTag::Shell));

                if is_shell_script {
                    // Not counted: this copies a command, and running it records the access
                    let command = format!("bkmr open --no-edit {} --", bookmark.id.unwrap_or(0));
                    copy_url_to_clipboard(&command, services.clipboard_service.clone())?;
                } else {
                    services.action_service.record_access(bookmark);
                    copy_bookmark_url_to_clipboard(
                        bookmark,
                        services.interpolation_service.clone(),
                        services.clipboard_service.clone(),
                    )?;
                }
            }
        }
        (KeyCode::Char('e'), m) if m.contains(KeyModifiers::CONTROL) => {
            edit_bookmarks(
                ids,
                false,
                services.bookmark_service.clone(),
                services.template_service.clone(),
                settings,
            )?;
        }
        (KeyCode::Char('d'), m) if m.contains(KeyModifiers::CONTROL) => {
            delete_bookmarks(ids, services.bookmark_service.clone(), settings)?;
        }
        (KeyCode::Char('a'), m) if m.contains(KeyModifiers::CONTROL) => {
            if let Some(bookmark) = selected_bookmarks.first() {
                if let Some(id) = bookmark.id {
                    clone_bookmark(
                        id,
                        services.bookmark_service.clone(),
                        services.template_service.clone(),
                    )?;
                }
            }
        }
        (KeyCode::Char('p'), m) if m.contains(KeyModifiers::CONTROL) => {
            if let Some(bookmark) = selected_bookmarks.first() {
                // `bookmark` was loaded before this access, so details report the prior state, as `show` does
                services.action_service.record_access(bookmark);
                let _ = execute!(std::io::stdout(), Clear(ClearType::FromCursorDown));
                let embedded_ids = lookup_embedded_ids(&*services.bookmark_service);
                let details = bookmark_commands::show_bookmark_details(
                    bookmark,
                    embedded_ids.as_ref(),
                    !settings.no_color,
                    services,
                );
                print!("{}", details);
            }
        }
        _ => {
            debug!("Unhandled key: {:?}", key);
        }
    }

    Ok(())
}

/// Reset terminal state after skim exit.
/// Skipped in --stdout mode to avoid polluting captured output.
fn reset_terminal_state(skip: bool) {
    if skip {
        return;
    }
    let mut stdout = std::io::stdout();
    let _ = execute!(
        stdout,
        crossterm::style::ResetColor,
        crossterm::cursor::Show
    );
    let _ = stdout.flush();
}

/// Build a skim item source whose sender is already dropped.
///
/// Why not `Skim::run_items`: skim < 5.7.2 keeps its sender alive for the whole
/// session, so skim's collector thread never sees the channel close and keeps
/// calling kanal's `recv_timeout(1ms)`, which busy-yields instead of parking.
/// Result: one core pinned at ~100% for as long as the picker is open.
/// Dropping the sender lets the collector exit once all items are consumed.
/// Upstream: https://github.com/skim-rs/skim/issues/1181 — fixed in skim 5.7.2
/// (`run_items` now drops its sender). Kept for now; revert to
/// `Skim::run_items` once the skim dependency is >= 5.7.2.
fn closed_item_receiver<I, T>(items: I) -> SkimItemReceiver
where
    I: IntoIterator<Item = T>,
    T: SkimItem,
{
    let (tx, rx) = unbounded();
    let batch: Vec<Arc<dyn SkimItem>> = items
        .into_iter()
        .map(|item| Arc::new(item) as Arc<dyn SkimItem>)
        .collect();
    // Cannot fail: unbounded channel and `rx` is still held here.
    let _ = tx.send(batch);
    drop(tx);
    rx
}

/// One restorable backup entry in the `restore --from` picker
pub struct RestorePickItem {
    pub id: i32,
    pub display: String,
    /// Unified diff from the current state to the backup's
    pub preview: String,
}

impl SkimItem for RestorePickItem {
    fn text(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.display)
    }

    fn preview(&self, _context: PreviewContext) -> ItemPreview {
        ItemPreview::AnsiText(self.preview.clone())
    }

    fn output(&self) -> Cow<'_, str> {
        Cow::Owned(self.id.to_string())
    }
}

/// Multi-select of backup entries with their diffs as preview. All start selected, since the
/// user came from a plan proposing all of them. `None` if cancelled.
pub fn pick_restore_ids(items: Vec<RestorePickItem>) -> CliResult<Option<Vec<i32>>> {
    let mut options = SkimOptions::default();
    options.multi = true;
    options.pre_select_n = items.len();
    options.ansi = true;
    options.query = Some("".to_string());
    options.header = Some("TAB toggle · ENTER restore selected · ESC cancel".to_string());
    options.preview = Some("".to_string());
    options.preview_window = "right:60%:wrap".into();
    options.bind = vec!["enter:accept".to_string(), "esc:abort".to_string()];
    let options = options.build();

    let output = Skim::run_with(options, Some(closed_item_receiver(items)))
        .map_err(|e| crate::cli::error::CliError::CommandFailed(format!("Skim failed: {}", e)));
    reset_terminal_state(false);
    let output = output?;
    if output.is_abort {
        return Ok(None);
    }
    Ok(Some(
        output
            .selected_items
            .iter()
            .filter_map(|matched| matched.item.output().parse::<i32>().ok())
            .collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn given_keep_order_when_building_skim_options_then_typing_does_not_resort() {
        let options = skim_options("classic", true, &crate::config::FzfOpts::default());

        assert!(options.no_sort);
    }

    #[test]
    fn given_no_keep_order_when_building_skim_options_then_skim_sorts_by_match_score() {
        let options = skim_options("classic", false, &crate::config::FzfOpts::default());

        assert!(!options.no_sort);
    }

    #[test]
    fn given_enhanced_style_when_building_skim_options_then_preview_is_on() {
        let enhanced = skim_options("enhanced", false, &crate::config::FzfOpts::default());
        let classic = skim_options("classic", false, &crate::config::FzfOpts::default());

        assert!(enhanced.preview.is_some());
        assert!(classic.preview.is_none());
    }

    #[test]
    fn given_extended_skim_query_when_query_may_match_then_keeps_the_preview() {
        // skim matches `bar foo` in any order, and `!x`, `^x`, `x$`, `'x`, `a | b` are operators
        let text = "7: foo something bar";
        for query in ["bar foo", "!zzz", "^7", "bar$", "'foo", "zzz | foo"] {
            assert!(query_may_match(query, text), "{query:?}");
        }
    }

    #[test]
    fn given_plain_query_when_query_may_match_then_checks_subsequence() {
        let text = "7: foo something bar";

        assert!(query_may_match("fsb", text));
        assert!(!query_may_match("zzz", text));
    }

    #[test]
    fn given_title_and_content_with_brackets_when_classic_display_then_segments_cover_their_fields()
    {
        // Arrange: `>`, `<`, `[` and `(` in title and content once confused the segment search
        let tags = ["shell", "tool"]
            .iter()
            .map(|t| crate::domain::tag::Tag::new(t).unwrap())
            .collect();
        let mut bookmark =
            Bookmark::new("[ -f x ] && echo (a > b)", "a -> b Vec<T>", "", tags).unwrap();
        bookmark.set_id(7);
        let mut settings = crate::config::Settings::default();
        settings.fzf_opts.show_tags = true;
        settings.fzf_opts.show_action = true;
        settings.fzf_opts.no_url = false;

        // Act
        let (text, segments) = classic_display(&bookmark, 2, "Copy", &settings);

        // Assert
        let coloured: Vec<(&str, Color)> = segments
            .iter()
            .map(|&(start, end, color)| (&text[start..end], color))
            .collect();
        assert_eq!(
            coloured,
            vec![
                ("a -> b Vec<T>", Color::Green),
                ("<[ -f x ] && echo (a > b)>", Color::Yellow),
                ("(Copy)", Color::Cyan),
                ("[shell,tool]", Color::Magenta),
            ]
        );
        assert!(
            segments.windows(2).all(|w| w[0].1 <= w[1].0),
            "{segments:?}"
        );
    }

    #[test]
    fn given_items_when_receiver_drained_then_all_items_delivered() {
        let rx = closed_item_receiver(vec!["a".to_string(), "b".to_string()]);

        let delivered: Vec<String> = rx
            .recv()
            .expect("first batch must be delivered")
            .iter()
            .map(|item| item.text().to_string())
            .collect();

        assert_eq!(delivered, vec!["a", "b"]);
    }

    #[test]
    fn given_items_when_receiver_drained_then_channel_reports_closed() {
        // skim's collector thread only stops polling when the channel closes;
        // an open channel means a CPU-burning spin for the picker's lifetime.
        let rx = closed_item_receiver(vec!["a".to_string()]);
        rx.recv().expect("first batch must be delivered");

        assert!(
            rx.is_terminated(),
            "channel must be closed after all items are consumed"
        );
    }

    #[test]
    fn given_more_items_than_one_batch_when_drained_then_every_item_delivered() {
        let items: Vec<String> = (0..2500).map(|i| i.to_string()).collect();
        let rx = closed_item_receiver(items);

        let mut count = 0;
        // Non-blocking drain: a blocking recv() would hang forever if the
        // channel stays open, which is exactly the bug under test.
        while let Ok(Some(batch)) = rx.try_recv() {
            count += batch.len();
        }

        assert_eq!(count, 2500);
    }

    mod access_tracking {
        use super::super::*;
        use crate::config::Settings;
        use crate::domain::tag::Tag;
        use crate::infrastructure::clipboard::DummyClipboardService;
        use crate::util::test_service_container::TestServiceContainer;
        use std::collections::HashSet;
        use std::sync::Arc;

        // The dummy clipboard keeps these tests off the developer's real clipboard.
        fn services_with_dummy_clipboard(test: &TestServiceContainer) -> ServiceContainer {
            ServiceContainer {
                bookmark_repository: test.bookmark_repository.clone(),
                embedder: test.embedder.clone(),
                vector_repository: test.vector_repository.clone(),
                bookmark_service: test.bookmark_service.clone(),
                tag_service: test.tag_service.clone(),
                action_service: test.action_service.clone(),
                blob_service: test.blob_service.clone(),
                clipboard_service: Arc::new(DummyClipboardService::new()),
                interpolation_service: test.interpolation_service.clone(),
                template_service: test.template_service.clone(),
            }
        }

        fn add_bookmark(services: &ServiceContainer, content: &str, tag: &str) -> Bookmark {
            let tags = HashSet::from([Tag::new(tag).unwrap()]);
            services
                .bookmark_service
                .add_bookmark(
                    content,
                    Some(content),
                    None,
                    Some(&tags),
                    false,
                    Some(false),
                    None,
                )
                .unwrap()
        }

        fn reload(services: &ServiceContainer, bookmark: &Bookmark) -> Bookmark {
            services
                .bookmark_service
                .get_bookmark(bookmark.id.unwrap())
                .unwrap()
                .unwrap()
        }

        fn ctrl(letter: char) -> KeyEvent {
            KeyEvent::new(KeyCode::Char(letter), KeyModifiers::CONTROL)
        }

        #[test]
        fn given_enter_with_stdout_when_key_handled_then_records_access() {
            let test = TestServiceContainer::new();
            let services = services_with_dummy_clipboard(&test);
            let added = add_bookmark(&services, "fzf stdout content", "_snip_");
            // Reloaded: the stored timestamp is less precise than the one from add_bookmark
            let bookmark = reload(&services, &added);

            handle_final_key(
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                std::slice::from_ref(&bookmark),
                true,
                &services,
                &Settings::default(),
            )
            .unwrap();

            let stored = reload(&services, &bookmark);
            assert_eq!(stored.access_count, 1);
            assert!(stored.accessed_at.is_some());
            assert_eq!(stored.updated_at, bookmark.updated_at);
        }

        #[test]
        fn given_ctrl_o_on_snippet_when_key_handled_then_records_access() {
            let test = TestServiceContainer::new();
            let services = services_with_dummy_clipboard(&test);
            let bookmark = add_bookmark(&services, "fzf ctrl-o content", "_snip_");

            handle_final_key(
                ctrl('o'),
                std::slice::from_ref(&bookmark),
                false,
                &services,
                &Settings::default(),
            )
            .unwrap();

            assert_eq!(reload(&services, &bookmark).access_count, 1);
        }

        #[test]
        fn given_ctrl_y_on_snippet_when_key_handled_then_records_access() {
            let test = TestServiceContainer::new();
            let services = services_with_dummy_clipboard(&test);
            let bookmark = add_bookmark(&services, "fzf ctrl-y content", "_snip_");

            handle_final_key(
                ctrl('y'),
                std::slice::from_ref(&bookmark),
                false,
                &services,
                &Settings::default(),
            )
            .unwrap();

            assert_eq!(reload(&services, &bookmark).access_count, 1);
        }

        #[test]
        fn given_ctrl_y_on_shell_script_when_key_handled_then_does_not_record_access() {
            // This copies a `bkmr open` command rather than the script. The access is
            // recorded when that command runs, so counting the copy too would count twice.
            let test = TestServiceContainer::new();
            let services = services_with_dummy_clipboard(&test);
            let bookmark = add_bookmark(&services, "echo fzf shell", "_shell_");

            handle_final_key(
                ctrl('y'),
                std::slice::from_ref(&bookmark),
                false,
                &services,
                &Settings::default(),
            )
            .unwrap();

            assert_eq!(reload(&services, &bookmark).access_count, 0);
        }

        #[test]
        fn given_ctrl_p_when_key_handled_then_records_access() {
            let test = TestServiceContainer::new();
            let services = services_with_dummy_clipboard(&test);
            let bookmark = add_bookmark(&services, "fzf ctrl-p content", "_snip_");

            handle_final_key(
                ctrl('p'),
                std::slice::from_ref(&bookmark),
                false,
                &services,
                &Settings::default(),
            )
            .unwrap();

            assert_eq!(reload(&services, &bookmark).access_count, 1);
        }
    }
}
