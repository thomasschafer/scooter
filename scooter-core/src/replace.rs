use anyhow::Context;
use rayon::prelude::{IntoParallelIterator, ParallelIterator};
use std::{
    borrow::Cow,
    collections::HashMap,
    fs::{self, File},
    io::{BufReader, BufWriter, Read, Write},
    num::NonZero,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tempfile::NamedTempFile;
use tokio::{
    sync::mpsc::{UnboundedReceiver, UnboundedSender},
    task::JoinHandle,
};

use crate::{
    app::{BackgroundProcessingEvent, Event, EventHandlingResult},
    commands::CommandResults,
    encoding::{self, DecodedFile, LineKind, Replacement},
    file_content::FileContentProvider,
    line_index::LineIndex,
    line_reader::BufReadExt,
    replace,
    search::{
        self, FileSearcher, MatchContent, MatchMode, SearchResult, SearchResultWithReplacement,
        SearchType,
    },
};

#[cfg(unix)]
fn create_temp_file_in_with_permissions(
    parent_dir: &Path,
    original_file_path: &Path,
) -> anyhow::Result<NamedTempFile> {
    let original_permissions = fs::metadata(original_file_path)?.permissions();
    let temp_file = NamedTempFile::new_in(parent_dir)?;
    fs::set_permissions(temp_file.path(), original_permissions)?;
    Ok(temp_file)
}

#[cfg(not(unix))]
fn create_temp_file_in_with_permissions(
    parent_dir: &Path,
    _original_file_path: &Path,
) -> anyhow::Result<NamedTempFile> {
    Ok(NamedTempFile::new_in(parent_dir)?)
}

pub fn split_results(
    results: Vec<SearchResultWithReplacement>,
) -> (
    Vec<SearchResultWithReplacement>,
    Vec<SearchResultWithReplacement>,
    usize,
) {
    let (included, excluded): (Vec<_>, Vec<_>) = results
        .into_iter()
        .partition(|res| res.search_result.included);
    let num_ignored = excluded.len();
    let (replaceable, preview_errored): (Vec<_>, Vec<_>) = included
        .into_iter()
        .partition(|res| res.preview_error.is_none());
    (replaceable, preview_errored, num_ignored)
}

fn group_results(
    included: Vec<SearchResultWithReplacement>,
) -> HashMap<Option<PathBuf>, Vec<SearchResultWithReplacement>> {
    let mut path_groups = HashMap::<Option<PathBuf>, Vec<SearchResultWithReplacement>>::new();
    for res in included {
        path_groups
            .entry(res.search_result.path.clone())
            .or_default()
            .push(res);
    }
    path_groups
}

pub fn spawn_replace_included<T: Fn(SearchResultWithReplacement) + Send + Sync + 'static>(
    search_results: Vec<SearchResultWithReplacement>,
    cancelled: Arc<AtomicBool>,
    replacements_completed: Arc<AtomicUsize>,
    validation_search_config: Option<FileSearcher>,
    file_content_provider: Arc<dyn FileContentProvider>,
    on_completion: T,
) -> usize {
    let (included, preview_errored, num_ignored) = split_results(search_results);

    thread::spawn(move || {
        for mut result in preview_errored {
            let error = result
                .preview_error
                .take()
                .expect("preview_errored results must have preview_error set");
            result.replace_result = Some(ReplaceResult::Error(error));
            replacements_completed.fetch_add(1, Ordering::Relaxed);
            on_completion(result);
        }

        let path_groups = group_results(included);

        let num_threads = thread::available_parallelism()
            .map_or(4, NonZero::get)
            .min(12);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(num_threads)
            .build()
            .unwrap();

        pool.install(|| {
            path_groups.into_par_iter().for_each(|(path, mut results)| {
                if cancelled.load(Ordering::Relaxed) {
                    return;
                }

                if let Some(config) = &validation_search_config
                    && let Err(e) = validate_search_result_correctness(
                        config,
                        &results,
                        file_content_provider.as_ref(),
                    )
                {
                    for res in &mut results {
                        res.replace_result =
                            Some(ReplaceResult::Error(format!("Validation failed: {e}")));
                    }
                    for result in results {
                        on_completion(result);
                    }
                    return;
                }
                if let Err(file_err) = replace_in_file(&mut results) {
                    for res in &mut results {
                        res.replace_result = Some(ReplaceResult::Error(file_err.to_string()));
                    }
                }
                if let Some(path) = path.as_ref() {
                    file_content_provider.invalidate(path);
                }
                replacements_completed.fetch_add(results.len(), Ordering::Relaxed);

                for result in results {
                    on_completion(result);
                }
            });
        });
    });

    num_ignored
}

fn validate_search_result_correctness(
    validation_search_config: &FileSearcher,
    results: &[SearchResultWithReplacement],
    file_content_provider: &dyn FileContentProvider,
) -> anyhow::Result<()> {
    let Some(res) = results.first() else {
        return Ok(());
    };
    let expected_path = res
        .search_result
        .path
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("Expected file path for validation"))?;

    if !results
        .iter()
        .all(|r| r.search_result.path.as_ref() == Some(expected_path))
    {
        anyhow::bail!("Validation expects all results to share the same path");
    }

    // For advanced regex lookarounds, the replacement must be computed with full-file context.
    // Without the surrounding text, lookbehind/lookahead checks fail.
    let needs_context = validation_search_config.search().needs_haystack_context()
        && results
            .iter()
            .any(|r| matches!(r.search_result.content, MatchContent::ByteRange { .. }));

    // Read the full file once when context is required; all results are for the same file.
    // Route through the FileContentProvider so the TUI can reuse its file cache.
    let haystack = if needs_context {
        Some(read_validation_haystack(
            expected_path,
            file_content_provider,
        )?)
    } else {
        None
    };

    for res in results {
        let expected = match &res.search_result.content {
            MatchContent::Line { .. } => replace_all_if_match(
                res.search_result.content.matched_text(),
                validation_search_config.search(),
                validation_search_config.replace(),
            ),
            MatchContent::ByteRange {
                byte_start,
                byte_end,
                ..
            } => {
                let replacement = if let Some(haystack) = haystack.as_deref() {
                    replacement_for_match_in_haystack(
                        validation_search_config.search(),
                        validation_search_config.replace(),
                        haystack,
                        *byte_start,
                        *byte_end,
                    )
                    .ok_or_else(|| anyhow::anyhow!("Expected match at byte range for validation"))?
                } else {
                    replacement_for_match(
                        res.search_result.content.matched_text(),
                        validation_search_config.search(),
                        validation_search_config.replace(),
                    )
                };
                Some(replacement)
            }
        };
        let actual = &res.replacement;
        anyhow::ensure!(
            expected.as_ref() == Some(actual),
            "Expected replacement does not match actual"
        );
    }
    Ok(())
}

fn read_validation_haystack(
    path: &Path,
    file_content_provider: &dyn FileContentProvider,
) -> anyhow::Result<Arc<String>> {
    file_content_provider
        .read_to_string(path)
        .map_err(|e| anyhow::anyhow!("Failed to read file for replacement validation: {e}"))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReplaceState {
    pub num_successes: usize,
    pub num_ignored: usize,
    pub errors: Vec<SearchResultWithReplacement>,
    pub replacement_errors_pos: usize,
}

impl ReplaceState {
    #[allow(clippy::needless_pass_by_value)]
    pub(crate) fn handle_command_results(&mut self, event: CommandResults) -> EventHandlingResult {
        #[allow(clippy::match_same_arms)]
        match event {
            CommandResults::ScrollErrorsDown => {
                self.scroll_replacement_errors_down();
                EventHandlingResult::Rerender
            }
            CommandResults::ScrollErrorsUp => {
                self.scroll_replacement_errors_up();
                EventHandlingResult::Rerender
            }
            CommandResults::Quit => EventHandlingResult::Exit(None),
        }
    }

    pub fn scroll_replacement_errors_up(&mut self) {
        if self.replacement_errors_pos == 0 {
            self.replacement_errors_pos = self.errors.len();
        }
        self.replacement_errors_pos = self.replacement_errors_pos.saturating_sub(1);
    }

    pub fn scroll_replacement_errors_down(&mut self) {
        if self.replacement_errors_pos >= self.errors.len().saturating_sub(1) {
            self.replacement_errors_pos = 0;
        } else {
            self.replacement_errors_pos += 1;
        }
    }
}

#[derive(Debug)]
pub struct PerformingReplacementState {
    pub processing_receiver: UnboundedReceiver<BackgroundProcessingEvent>,
    pub cancelled: Arc<AtomicBool>,
    pub replacement_started: Instant,
    pub num_replacements_completed: Arc<AtomicUsize>,
    pub total_replacements: usize,
}

impl PerformingReplacementState {
    pub fn new(
        processing_receiver: UnboundedReceiver<BackgroundProcessingEvent>,
        cancelled: Arc<AtomicBool>,
        num_replacements_completed: Arc<AtomicUsize>,
        total_replacements: usize,
    ) -> Self {
        Self {
            processing_receiver,
            cancelled,
            replacement_started: Instant::now(),
            num_replacements_completed,
            total_replacements,
        }
    }
}

pub fn perform_replacement(
    search_results: Vec<SearchResultWithReplacement>,
    background_processing_sender: UnboundedSender<BackgroundProcessingEvent>,
    cancelled: Arc<AtomicBool>,
    replacements_completed: Arc<AtomicUsize>,
    event_sender: UnboundedSender<Event>,
    validation_search_config: Option<FileSearcher>,
    file_content_provider: Arc<dyn FileContentProvider>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let num_ignored = replace::spawn_replace_included(
            search_results,
            cancelled,
            replacements_completed,
            validation_search_config,
            file_content_provider,
            move |result| {
                let _ = tx.send(result); // Ignore error if receiver is dropped
            },
        );

        let mut rerender_interval = tokio::time::interval(Duration::from_millis(92)); // Slightly random duration so that time taken isn't a round number

        let mut replacement_results = Vec::new();
        loop {
            tokio::select! {
                res = rx.recv() => match res {
                    Some(res) => replacement_results.push(res),
                    None => break,
                },
                _ = rerender_interval.tick() => {
                    let _ = event_sender.send(Event::Rerender);
                }
            }
        }

        let _ = event_sender.send(Event::Rerender);

        let stats = crate::replace::calculate_statistics(replacement_results);
        // Ignore error: we may have gone back to the previous screen
        let _ = background_processing_sender.send(BackgroundProcessingEvent::ReplacementCompleted(
            ReplaceState {
                num_successes: stats.num_successes,
                num_ignored,
                errors: stats.errors,
                replacement_errors_pos: 0,
            },
        ));
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplaceResult {
    Success,
    Error(String),
}

/// Sorts by byte offset, and detects and marks conflicting byte-range replacements.
/// Two replacements conflict if their byte ranges overlap.
/// Only valid for `ByteRange` content - panics if `Lines` content is encountered.
fn mark_conflicting_replacements(results: &mut [SearchResultWithReplacement]) {
    // Sort by byte_start
    results.sort_by_key(|r| match &r.search_result.content {
        MatchContent::ByteRange { byte_start, .. } => *byte_start,
        MatchContent::Line { .. } => {
            panic!(
                "mark_conflicting_replacements called with Lines content - use only for byte-mode"
            )
        }
    });

    let mut last_end_byte: Option<usize> = None;

    for result in results {
        let MatchContent::ByteRange {
            byte_start,
            byte_end,
            ..
        } = &result.search_result.content
        else {
            panic!(
                "mark_conflicting_replacements called with Lines content - use only for byte-mode"
            )
        };

        if last_end_byte.is_some_and(|last_end| *byte_start < last_end) {
            result.replace_result = Some(ReplaceResult::Error(
                "Conflicts with previous replacement".to_owned(),
            ));
        } else {
            last_end_byte = Some(*byte_end);
        }
    }
}

/// NOTE: this should only be called with search results from the same file
// TODO: enforce the above via types
pub fn replace_in_file(results: &mut [SearchResultWithReplacement]) -> anyhow::Result<()> {
    let file_path = match results {
        [r, ..] => r.search_result.path.clone(),
        [] => return Ok(()),
    };
    assert!(results.iter().all(|r| r.search_result.path == file_path));

    let file_path = file_path.expect("File path must be present when searching in files");

    debug_assert!(
        results.iter().all(|r| r.preview_error.is_none()),
        "preview-errored results should not reach replace_in_file"
    );
    assert!(
        results.iter().all(|r| r.replace_result.is_none()),
        "replace_in_file should only be called with results that haven't been replaced"
    );
    let match_mode =
        search::match_mode_of_results(results).expect("replace_in_file called with empty results");
    if match_mode == MatchMode::ByteRange {
        mark_conflicting_replacements(results);
        if results.iter().all(|r| r.replace_result.is_some()) {
            return Ok(());
        }
    }
    let initial_results: Vec<_> = results.iter().map(|r| r.replace_result.clone()).collect();

    let decoder = encoding::FileDecoder::new(file_path.as_path());

    // Stream the file on the assumption that it's UTF-8 (which is checked as it's read), so that
    // the whole file doesn't need to be read into memory in the common case
    let streamed = rewrite_streaming(&file_path, |input, output| {
        let mut input = encoding::Utf8ValidatingReader::new(input);
        match match_mode {
            MatchMode::Line => replace_lines(
                &mut input,
                output,
                results,
                &decoder,
                AsciiLineEncoding::Utf8,
            ),
            MatchMode::ByteRange => replace_byte_ranges(&mut input, output, results),
        }
    });
    match streamed {
        Ok(()) => return Ok(()),
        Err(e) if encoding::is_invalid_utf8_error(&e) => {}
        Err(e) => return Err(e),
    }

    for (res, initial) in results.iter_mut().zip(initial_results) {
        res.replace_result = initial;
    }
    match match_mode {
        // Lines are replaced independently, so the file can still be streamed
        MatchMode::Line => rewrite_streaming(&file_path, |mut input, output| {
            replace_lines(
                &mut input,
                output,
                results,
                &decoder,
                AsciiLineEncoding::FileDefault,
            )
        }),
        MatchMode::ByteRange => replace_in_decoded_file(&file_path, results),
    }
}

/// Rewrites the file at `file_path` by streaming its contents through `rewrite` (see
/// [`write_file_with`])
fn rewrite_streaming(
    file_path: &Path,
    rewrite: impl FnOnce(File, &mut BufWriter<&mut File>) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    write_file_with(file_path, |output| rewrite(File::open(file_path)?, output))
}

/// Replaces the contents of the file at `file_path` with `bytes` (see [`write_file_with`])
fn write_file(file_path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    write_file_with(file_path, |output| Ok(output.write_all(bytes)?))
}

/// Replaces the contents of the file at `file_path` with the output of `write`, via a temporary
/// file so that the file is never left partially written, or modified at all if `write` fails
fn write_file_with(
    file_path: &Path,
    write: impl FnOnce(&mut BufWriter<&mut File>) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let parent_dir = file_path.parent().unwrap_or(Path::new("."));
    let mut temp_file = create_temp_file_in_with_permissions(parent_dir, file_path)?;
    let mut output = BufWriter::new(temp_file.as_file_mut());
    write(&mut output)?;
    output.flush()?;
    drop(output);
    temp_file.persist(file_path)?;
    encoding::forget_file_encoding(file_path);
    Ok(())
}

const FILE_CHANGED_ERROR: &str = "File changed since last search";

/// How to encode non-ASCII replacements on lines that are entirely ASCII
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AsciiLineEncoding {
    /// As UTF-8, as the file is assumed to be valid UTF-8
    Utf8,
    /// Consistently with the rest of the file, which isn't valid UTF-8 (see
    /// [`encoding::FileDecoder::default_encoding`])
    FileDefault,
}

/// Line-mode replacement: replaces each line containing a match with its replacement, reading the
/// original content from `input` and writing the updated content to `output`
fn replace_lines(
    input: &mut impl Read,
    output: &mut impl Write,
    results: &mut [SearchResultWithReplacement],
    decoder: &encoding::FileDecoder<&Path>,
    ascii_line_encoding: AsciiLineEncoding,
) -> anyhow::Result<()> {
    let mut line_map: HashMap<usize, &mut SearchResultWithReplacement> = results
        .iter_mut()
        .map(|res| (res.search_result.start_line_number(), res))
        .collect();

    for (idx, line_result) in BufReader::new(input).lines_with_endings().enumerate() {
        let line_number = idx + 1;
        let (mut line_bytes, line_ending) = line_result?;

        if let Some(res) = line_map.get_mut(&line_number) {
            let MatchContent::Line { content, .. } = &res.search_result.content else {
                unreachable!("Line-mode must have Lines content")
            };

            res.replace_result = Some(
                match replace_line(
                    &line_bytes,
                    content,
                    &res.replacement,
                    decoder,
                    ascii_line_encoding,
                ) {
                    Ok(replaced) => {
                        line_bytes = replaced;
                        ReplaceResult::Success
                    }
                    Err(e) => ReplaceResult::Error(e),
                },
            );
        }

        line_bytes.extend(line_ending.as_bytes());
        output.write_all(&line_bytes)?;
    }

    Ok(())
}

/// Returns the bytes that `line` (excluding its line ending) should be replaced with, provided that
/// it still decodes to `expected`. The replacement is encoded in the same encoding as the line
/// (see [`encoding`]).
fn replace_line(
    line: &[u8],
    expected: &str,
    replacement: &str,
    decoder: &encoding::FileDecoder<&Path>,
    ascii_line_encoding: AsciiLineEncoding,
) -> Result<Vec<u8>, String> {
    let line_encoding = if line == expected.as_bytes() {
        if line.is_ascii() && !replacement.is_ascii() {
            match ascii_line_encoding {
                AsciiLineEncoding::Utf8 => encoding_rs::UTF_8,
                AsciiLineEncoding::FileDefault => decoder
                    .default_encoding()
                    .map_err(|e| format!("Failed to determine the encoding of the file: {e}"))?,
            }
        } else {
            encoding_rs::UTF_8
        }
    } else {
        let decoded_line = decoder.decode_line(line.to_vec());
        match decoded_line.kind {
            LineKind::Legacy(encoding) if decoded_line.text == expected => encoding,
            LineKind::Opaque => return Err(encoding::OPAQUE_LINE_ERROR.to_owned()),
            LineKind::Utf8 | LineKind::Legacy(_) => return Err(FILE_CHANGED_ERROR.to_owned()),
        }
    };
    encoding::encode(replacement, line_encoding).map_err(|e| e.to_string())
}

/// Byte-mode replacement: replaces the byte range of each result, reading the original content
/// from `input` and writing the updated content to `output`. Results that already have a
/// `replace_result` set (e.g. conflicting replacements) are skipped.
fn replace_byte_ranges(
    input: &mut impl Read,
    output: &mut impl Write,
    results: &mut [SearchResultWithReplacement],
) -> anyhow::Result<()> {
    let mut to_replace: Vec<_> = results
        .iter_mut()
        .filter(|r| r.replace_result.is_none())
        .collect();

    to_replace.sort_by_key(|r| match &r.search_result.content {
        MatchContent::ByteRange { byte_start, .. } => *byte_start,
        MatchContent::Line { .. } => unreachable!(),
    });

    let mut current_pos: usize = 0;

    for result in to_replace {
        let MatchContent::ByteRange {
            byte_start,
            byte_end,
            content,
            ..
        } = &result.search_result.content
        else {
            unreachable!()
        };

        // Copy bytes from current_pos to byte_start
        if *byte_start > current_pos {
            let bytes_to_copy = byte_start - current_pos;
            std::io::copy(&mut input.by_ref().take(bytes_to_copy as u64), output)?;
        }

        // Read the expected match bytes
        let match_len = byte_end - byte_start;
        let mut actual_bytes = Vec::with_capacity(match_len);
        let bytes_read = input
            .by_ref()
            .take(match_len as u64)
            .read_to_end(&mut actual_bytes)?;

        if bytes_read < match_len {
            // Hit EOF before reading full match - write what we got and break
            // Leave replace_result as None, `calculate_statistics` will mark as error
            output.write_all(&actual_bytes)?;
            break;
        }

        // Full read - check if content matches
        if actual_bytes != content.as_bytes() {
            result.replace_result = Some(ReplaceResult::Error(FILE_CHANGED_ERROR.to_owned()));
            output.write_all(&actual_bytes)?;
        } else {
            result.replace_result = Some(ReplaceResult::Success);
            output.write_all(result.replacement.as_bytes())?;
        }
        current_pos = *byte_end;
    }

    // Copy remaining bytes
    std::io::copy(input, output)?;
    Ok(())
}

/// Performs byte-range replacements in a file that isn't valid UTF-8, by decoding it (see
/// [`encoding`]). The search results must have been computed against the decoded text.
fn replace_in_decoded_file(
    file_path: &Path,
    results: &mut [SearchResultWithReplacement],
) -> anyhow::Result<()> {
    let decoded = encoding::decode(fs::read(file_path)?);
    let text = decoded.text();

    // Locate each match in the decoded text, checking that it hasn't changed since the search
    let mut located = vec![];
    for (idx, res) in results.iter_mut().enumerate() {
        if res.replace_result.is_some() {
            continue;
        }
        let MatchContent::ByteRange {
            byte_start,
            byte_end,
            content,
            ..
        } = &res.search_result.content
        else {
            unreachable!("Line-mode results are replaced by streaming the file")
        };
        let range = *byte_start..*byte_end;
        if text.get(range.clone()) == Some(content.as_str()) {
            located.push((idx, range));
        } else {
            res.replace_result = Some(ReplaceResult::Error(FILE_CHANGED_ERROR.to_owned()));
        }
    }
    located.sort_by_key(|(_, range)| range.start);

    let replaced = {
        let replacements: Vec<_> = located
            .iter()
            .map(|(idx, range)| Replacement {
                range: range.clone(),
                text: Cow::Borrowed(results[*idx].replacement.as_str()),
            })
            .collect();
        decoded.apply_replacements(&replacements)?
    };
    let any_succeeded = replaced.outcomes.iter().any(Result::is_ok);
    for ((idx, _), outcome) in located.iter().zip(replaced.outcomes) {
        results[*idx].replace_result = Some(match outcome {
            Ok(()) => ReplaceResult::Success,
            Err(e) => ReplaceResult::Error(e),
        });
    }

    if any_succeeded {
        write_file(file_path, &replaced.bytes)?;
    }
    Ok(())
}

/// Performs search and replace operations in a file
///
/// When multiline is enabled: reads the entire file into memory and performs replacements spanning multiple lines.
/// When multiline is disabled: reads line-by-line and performs replacements within lines.
///
/// # Arguments
///
/// * `file_path` - Path to the file to process
/// * `search` - The search pattern (fixed string, regex, or advanced regex)
/// * `replace` - The replacement string
/// * `multiline` - Whether to enable multiline replacement (whole-text matching)
///
/// # Returns
///
/// * `Ok(true)` if replacements were made in the file
/// * `Ok(false)` if no replacements were made (no matches found)
/// * `Err` if any errors occurred during the operation
pub fn replace_all_in_file(
    file_path: &Path,
    search: &SearchType,
    replace: &str,
    multiline: bool,
) -> anyhow::Result<bool> {
    if multiline {
        return replace_in_memory(file_path, search, replace);
    }

    replace_line_by_line(file_path, search, replace)
}

pub fn add_replacement(
    search_result: SearchResult,
    search: &SearchType,
    replace: &str,
) -> Option<SearchResultWithReplacement> {
    add_replacement_with_haystack(search_result, search, replace, None)
}

pub fn add_replacement_with_haystack(
    search_result: SearchResult,
    search: &SearchType,
    replace: &str,
    haystack: Option<&str>,
) -> Option<SearchResultWithReplacement> {
    let replacement = match &search_result.content {
        MatchContent::Line { .. } => {
            replace_all_if_match(search_result.content.matched_text(), search, replace)?
        }
        MatchContent::ByteRange {
            byte_start,
            byte_end,
            ..
        } => {
            if let Some(haystack) = haystack {
                replacement_for_match_in_haystack(search, replace, haystack, *byte_start, *byte_end)
                    .unwrap_or_else(|| {
                        replacement_for_match(search_result.content.matched_text(), search, replace)
                    })
            } else {
                replacement_for_match(search_result.content.matched_text(), search, replace)
            }
        }
    };
    Some(SearchResultWithReplacement {
        search_result,
        replacement,
        replace_result: None,
        preview_error: None,
    })
}

fn replace_line_by_line(
    file_path: &Path,
    search: &SearchType,
    replace: &str,
) -> anyhow::Result<bool> {
    let search_results = search::search_file(file_path, search, false)?;
    if !search_results.is_empty() {
        let mut replacement_results = search_results
            .into_iter()
            .map(|r| {
                add_replacement(r, search, replace).unwrap_or_else(|| {
                    panic!("Called add_replacement with non-matching search result")
                })
            })
            .collect::<Vec<_>>();
        replace_in_file(&mut replacement_results)?;

        let mut replaced = false;
        for res in &replacement_results {
            match &res.replace_result {
                Some(ReplaceResult::Success) => replaced = true,
                Some(ReplaceResult::Error(e)) => log::error!(
                    "Failed to replace on line {} of {}: {e}",
                    res.search_result.start_line_number(),
                    file_path.display()
                ),
                None => {}
            }
        }
        return Ok(replaced);
    }

    Ok(false)
}

fn replace_in_memory(file_path: &Path, search: &SearchType, replace: &str) -> anyhow::Result<bool> {
    let decoded = encoding::read_text(file_path).with_context(|| {
        format!(
            "Failed to read file for in-memory replacement: {}",
            file_path.display()
        )
    })?;
    let new_content = match &decoded {
        DecodedFile::Utf8(content) => match replace_all_if_match(content, search, replace) {
            Some(new_content) => new_content.into_bytes(),
            None => return Ok(false),
        },
        DecodedFile::NonUtf8(_) => {
            let mut replacements = replacements_in(decoded.text(), search, replace)?;
            // Consistent with searching, matches in lines that couldn't be decoded are skipped
            decoded.retain_replaceable(&mut replacements, |r| r.range.clone());
            if replacements.is_empty() {
                return Ok(false);
            }
            let replaced = decoded.apply_replacements(&replacements)?;

            let text_index = LineIndex::new(decoded.text());
            let mut any_succeeded = false;
            for (replacement, outcome) in replacements.iter().zip(&replaced.outcomes) {
                match outcome {
                    Ok(()) => any_succeeded = true,
                    Err(e) => log::error!(
                        "Failed to replace on line {} of {}: {e}",
                        text_index.line_number_at(replacement.range.start),
                        file_path.display()
                    ),
                }
            }
            if !any_succeeded {
                return Ok(false);
            }
            replaced.bytes
        }
    };
    write_file(file_path, &new_content)?;
    Ok(true)
}

/// Finds every match of `search` in `haystack` along with its replacement, in a single pass.
/// Applying all of the replacements is equivalent to [`replace_all_if_match`].
fn replacements_in<'a>(
    haystack: &str,
    search: &SearchType,
    replace: &'a str,
) -> anyhow::Result<Vec<Replacement<'a>>> {
    if haystack.is_empty() || search.is_empty() {
        return Ok(vec![]);
    }
    Ok(match search {
        SearchType::Fixed(fixed_str) => haystack
            .match_indices(fixed_str.as_str())
            .map(|(start, matched)| Replacement {
                range: start..start + matched.len(),
                text: Cow::Borrowed(replace),
            })
            .collect(),
        SearchType::Pattern(pattern) => pattern
            .captures_iter(haystack)
            .map(|caps| {
                let mut text = String::new();
                caps.expand(replace, &mut text);
                Replacement {
                    range: caps.get(0).expect("Group 0 is always present").range(),
                    text: Cow::Owned(text),
                }
            })
            .collect(),
        SearchType::PatternAdvanced(pattern) => pattern
            .captures_iter(haystack)
            .map(|caps| {
                let caps = caps?;
                let mut text = String::new();
                caps.expand(replace, &mut text);
                Ok(Replacement {
                    range: caps.get(0).expect("Group 0 is always present").range(),
                    text: Cow::Owned(text),
                })
            })
            .collect::<anyhow::Result<_>>()?,
    })
}

/// Calculate replacement text for a line containing matches.
///
/// This is used in line-mode search where we replace ALL occurrences of the pattern
/// on the line(s). Returns the full line content with all matches replaced.
///
/// For both fixed and pattern searches, this uses `replace_all` semantics.
///
/// # Arguments
///
/// * `line` - The string to search within
/// * `search` - The search pattern (fixed string, regex, or advanced regex)
/// * `replace` - The replacement string
///
/// # Returns
///
/// * `Some(String)` containing the string with ALL replacements if matches were found
/// * `None` if no matches were found
pub fn replace_all_if_match(line: &str, search: &SearchType, replace: &str) -> Option<String> {
    if line.is_empty() || search.is_empty() {
        return None;
    }

    if search::contains_search(line, search) {
        let replacement = match search {
            SearchType::Fixed(fixed_str) => line.replace(fixed_str, replace),
            SearchType::Pattern(pattern) => pattern.replace_all(line, replace).to_string(),
            SearchType::PatternAdvanced(pattern) => pattern.replace_all(line, replace).to_string(),
        };
        Some(replacement)
    } else {
        None
    }
}

/// Calculate replacement text for a specific matched substring.
///
/// This is used in byte-mode multiline search where we track individual matches
/// and need to replace only the specific occurrence. Returns the replacement text
/// that should substitute the matched portion.
///
/// For fixed searches, this simply returns the replacement string.
/// For pattern searches, this applies the regex replacement to the matched text.
///
/// # Arguments
///
/// * `matched_text` - The specific text that was matched
/// * `search` - The search pattern (fixed string, regex, or advanced regex)
/// * `replace` - The replacement string
///
/// # Returns
///
/// * `String` containing the replacement text for this specific match
pub fn replacement_for_match(matched_text: &str, search: &SearchType, replace: &str) -> String {
    match search {
        SearchType::Fixed(_) => replace.to_string(),
        SearchType::Pattern(pattern) => pattern.replace(matched_text, replace).to_string(),
        SearchType::PatternAdvanced(pattern) => pattern.replace(matched_text, replace).to_string(),
    }
}

/// Calculate replacement text for a specific match within a larger haystack.
///
/// This is used for byte-range matches where advanced regex lookarounds require
/// the surrounding context to compute the replacement correctly.
///
/// Returns `None` if the match cannot be found at the given byte range.
pub fn replacement_for_match_in_haystack(
    search: &SearchType,
    replace: &str,
    haystack: &str,
    byte_start: usize,
    byte_end: usize,
) -> Option<String> {
    let slice = haystack.get(byte_start..byte_end)?;

    match search {
        SearchType::Fixed(fixed_str) => {
            if slice != fixed_str {
                return None;
            }
            Some(replace.to_string())
        }
        // Searching from `byte_start` (rather than slicing the haystack) means that anchors and
        // word boundaries still take the preceding text into account
        SearchType::Pattern(pattern) => {
            let caps = pattern.captures_at(haystack, byte_start)?;
            let mat = caps.get(0)?;
            if mat.start() == byte_start && mat.end() == byte_end {
                let mut out = String::new();
                caps.expand(replace, &mut out);
                Some(out)
            } else {
                None
            }
        }
        // Unlike the above, we iterate from the start of the haystack, as `\G` matches depend on
        // where the previous match ended
        SearchType::PatternAdvanced(pattern) => {
            pattern.captures_iter(haystack).flatten().find_map(|caps| {
                let mat = caps.get(0)?;
                if mat.start() == byte_start && mat.end() == byte_end {
                    let mut out = String::new();
                    caps.expand(replace, &mut out);
                    Some(out)
                } else {
                    None
                }
            })
        }
    }
}

/// Interpret escape sequences in replacement text.
///
/// Converts:
/// - `\n` → newline
/// - `\r` → carriage return
/// - `\t` → tab
/// - `\\` → literal backslash
///
/// Other escape sequences are left as-is (e.g., `\x` remains `\x`).
pub fn interpret_escapes(s: &str) -> String {
    let mut result = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();

    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.peek() {
                Some('n') => {
                    chars.next();
                    result.push('\n');
                }
                Some('r') => {
                    chars.next();
                    result.push('\r');
                }
                Some('t') => {
                    chars.next();
                    result.push('\t');
                }
                Some('\\') => {
                    chars.next();
                    result.push('\\');
                }
                _ => {
                    // Leave unrecognized escape sequences as-is
                    result.push('\\');
                }
            }
        } else {
            result.push(c);
        }
    }

    result
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReplaceStats {
    pub num_successes: usize,
    pub errors: Vec<SearchResultWithReplacement>,
}

pub fn calculate_statistics<I>(results: I) -> ReplaceStats
where
    I: IntoIterator<Item = SearchResultWithReplacement>,
{
    let mut num_successes = 0;
    let mut errors = vec![];

    results.into_iter().for_each(|mut res| {
        assert!(
            res.search_result.included,
            "Expected only included results, found {res:?}"
        );
        debug_assert!(
            res.preview_error.is_none(),
            "preview_error should have been moved to replace_result before reaching calculate_statistics: {res:?}"
        );
        match &res.replace_result {
            Some(ReplaceResult::Success) => {
                num_successes += 1;
            }
            None => {
                res.replace_result = Some(ReplaceResult::Error(
                    "Failed to find search result in file".to_owned(),
                ));
                errors.push(res);
            }
            Some(ReplaceResult::Error(_)) => {
                errors.push(res);
            }
        }
    });

    ReplaceStats {
        num_successes,
        errors,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::Write,
        path::{Path, PathBuf},
    };

    use regex::Regex;
    use tempfile::{NamedTempFile, TempDir};

    use crate::{
        line_reader::LineEnding,
        replace::{
            ReplaceResult, add_replacement, replace_all_if_match, replace_all_in_file,
            replace_in_file, replace_in_memory, replace_line_by_line,
        },
        search::{
            MatchContent, SearchResult, SearchResultWithReplacement, SearchType, search_file,
        },
    };

    use crate::{
        app::EventHandlingResult,
        commands::CommandResults,
        replace::{self, ReplaceState},
    };

    use super::{interpret_escapes, replacement_for_match_in_haystack};

    fn line_content(result: &SearchResult) -> (&str, LineEnding) {
        match &result.content {
            MatchContent::Line {
                content,
                line_ending,
                ..
            } => (content, *line_ending),
            MatchContent::ByteRange { .. } => panic!("Expected Lines content"),
        }
    }

    fn byte_range_content(result: &SearchResult) -> &str {
        match &result.content {
            MatchContent::ByteRange { content, .. } => content,
            MatchContent::Line { .. } => panic!("Expected ByteRange"),
        }
    }

    fn byte_range_bytes(result: &SearchResult) -> (usize, usize) {
        match &result.content {
            MatchContent::ByteRange {
                byte_start,
                byte_end,
                ..
            } => (*byte_start, *byte_end),
            MatchContent::Line { .. } => panic!("Expected ByteRange"),
        }
    }

    mod interpret_escapes_tests {
        use super::*;

        #[test]
        fn test_newline() {
            assert_eq!(interpret_escapes(r"\n"), "\n");
            assert_eq!(interpret_escapes(r"foo\nbar"), "foo\nbar");
            assert_eq!(interpret_escapes(r"\n\n"), "\n\n");
        }

        #[test]
        fn test_tab() {
            assert_eq!(interpret_escapes(r"\t"), "\t");
            assert_eq!(interpret_escapes(r"foo\tbar"), "foo\tbar");
        }

        #[test]
        fn test_carriage_return() {
            assert_eq!(interpret_escapes(r"\r"), "\r");
            assert_eq!(interpret_escapes(r"\r\n"), "\r\n");
        }

        #[test]
        fn test_backslash() {
            assert_eq!(interpret_escapes(r"\\"), "\\");
            assert_eq!(interpret_escapes(r"\\n"), "\\n");
            assert_eq!(interpret_escapes(r"foo\\bar"), "foo\\bar");
        }

        #[test]
        fn test_unrecognized_escapes_left_as_is() {
            assert_eq!(interpret_escapes(r"\x"), "\\x");
            assert_eq!(interpret_escapes(r"\a"), "\\a");
            assert_eq!(interpret_escapes(r"\u0041"), "\\u0041");
        }

        #[test]
        fn test_trailing_backslash() {
            assert_eq!(interpret_escapes(r"foo\"), "foo\\");
        }

        #[test]
        fn test_no_escapes() {
            assert_eq!(interpret_escapes("hello world"), "hello world");
            assert_eq!(interpret_escapes(""), "");
        }

        #[test]
        fn test_mixed() {
            assert_eq!(
                interpret_escapes(r"line1\nline2\ttab\\slash"),
                "line1\nline2\ttab\\slash"
            );
        }
    }

    mod replacement_for_match_in_haystack_tests {
        use super::*;
        use fancy_regex::Regex as FancyRegex;
        use regex::Regex;

        #[test]
        fn test_fixed_string_match() {
            let haystack = "foo";
            let search = SearchType::Fixed("foo".to_string());
            let replacement =
                replacement_for_match_in_haystack(&search, "bar", haystack, 0, 3).unwrap();
            assert_eq!(replacement, "bar");
        }

        #[test]
        fn test_fixed_string_mismatch() {
            let haystack = "foo";
            let search = SearchType::Fixed("foo".to_string());
            assert!(replacement_for_match_in_haystack(&search, "bar", haystack, 0, 2).is_none());
        }

        #[test]
        fn test_regex_match() {
            let haystack = "abc123";
            let search = SearchType::Pattern(Regex::new(r"\d+").unwrap());
            let replacement =
                replacement_for_match_in_haystack(&search, "NUM", haystack, 3, 6).unwrap();
            assert_eq!(replacement, "NUM");
        }

        #[test]
        fn test_regex_match_with_capture_groups() {
            let haystack = "abc123def";
            let search = SearchType::Pattern(Regex::new(r"(\d+)").unwrap());
            let replacement =
                replacement_for_match_in_haystack(&search, "NUM-$1", haystack, 3, 6).unwrap();
            assert_eq!(replacement, "NUM-123");
        }

        #[test]
        fn test_advanced_regex_lookaround_match() {
            let haystack = "start\nmiddle\nend\n";
            let search = SearchType::PatternAdvanced(
                FancyRegex::new(r"(?<=start\n)middle(?=\nend)").unwrap(),
            );
            let start = haystack.find("middle").unwrap();
            let end = start + "middle".len();
            let replacement =
                replacement_for_match_in_haystack(&search, "REPLACED", haystack, start, end)
                    .unwrap();
            assert_eq!(replacement, "REPLACED");
        }

        #[test]
        fn test_advanced_regex_lookaround_with_capture_groups() {
            let haystack = "foo-123-bar";
            let search =
                SearchType::PatternAdvanced(FancyRegex::new(r"(?<=foo-)(\d+)(?=-bar)").unwrap());
            let start = haystack.find("123").unwrap();
            let end = start + "123".len();
            let replacement =
                replacement_for_match_in_haystack(&search, "ID:$1", haystack, start, end).unwrap();
            assert_eq!(replacement, "ID:123");
        }

        fn both_engines(pattern: &str) -> [SearchType; 2] {
            [
                SearchType::Pattern(Regex::new(pattern).unwrap()),
                SearchType::PatternAdvanced(FancyRegex::new(pattern).unwrap()),
            ]
        }

        #[test]
        fn test_anchors_use_surrounding_text() {
            let haystack = "bx\nb\n";
            for search in both_engines(r"(?m)(b$)|(b)") {
                assert_eq!(
                    replacement_for_match_in_haystack(&search, "[$1|$2]", haystack, 0, 1),
                    Some("[|b]".to_string()),
                    "{search:?}"
                );
                assert_eq!(
                    replacement_for_match_in_haystack(&search, "[$1|$2]", haystack, 3, 4),
                    Some("[b|]".to_string()),
                    "{search:?}"
                );
            }
            for search in both_engines(r"(?m)(^x)|(x)") {
                assert_eq!(
                    replacement_for_match_in_haystack(&search, "[$1|$2]", haystack, 1, 2),
                    Some("[|x]".to_string()),
                    "{search:?}"
                );
            }
        }

        #[test]
        fn test_advanced_regex_continuation_anchor() {
            // `\G` only matches where the previous match ended, so the replacement must be
            // computed as part of a search from the start of the haystack
            let haystack = "xfoo";
            let search = SearchType::PatternAdvanced(FancyRegex::new(r"(\Gfoo)|(foo)").unwrap());
            assert_eq!(
                replacement_for_match_in_haystack(&search, "[$1|$2]", haystack, 1, 4),
                Some("[|foo]".to_string())
            );
        }

        #[test]
        fn test_range_that_is_not_a_match() {
            let haystack = "abc123def";
            for search in both_engines(r"\d+") {
                // Only part of a match
                assert!(
                    replacement_for_match_in_haystack(&search, "N", haystack, 3, 5).is_none(),
                    "{search:?}"
                );
                // No match starting here
                assert!(
                    replacement_for_match_in_haystack(&search, "N", haystack, 0, 3).is_none(),
                    "{search:?}"
                );
            }
        }

        #[test]
        fn test_consistent_with_replace_all() {
            let haystack = "foo bar\nbaz\r\n\nfoo\nqux foo";
            for pattern in [
                r"(?m)(\w+)$",
                r"(?m)^(\w*)",
                r"(?m)$",
                r"\b(\w)",
                r"(o*)",
                r"(?mR)(.)$",
                r"(?s)(foo).*?(foo)",
            ] {
                for search in both_engines(pattern) {
                    let ranges: Vec<_> = match &search {
                        SearchType::Pattern(r) => {
                            r.find_iter(haystack).map(|m| m.range()).collect()
                        }
                        SearchType::PatternAdvanced(r) => {
                            r.find_iter(haystack).map(|m| m.unwrap().range()).collect()
                        }
                        SearchType::Fixed(_) => unreachable!(),
                    };
                    // Splicing each individual replacement into the haystack should give the
                    // same result as replacing all matches at once
                    let mut spliced = String::new();
                    let mut last_end = 0;
                    for range in ranges {
                        spliced.push_str(&haystack[last_end..range.start]);
                        spliced.push_str(
                            &replacement_for_match_in_haystack(
                                &search,
                                "<$1|$2>",
                                haystack,
                                range.start,
                                range.end,
                            )
                            .unwrap_or_else(|| panic!("{pattern}: no match at {range:?}")),
                        );
                        last_end = range.end;
                    }
                    spliced.push_str(&haystack[last_end..]);

                    let expected = match &search {
                        SearchType::Pattern(r) => r.replace_all(haystack, "<$1|$2>"),
                        SearchType::PatternAdvanced(r) => r.replace_all(haystack, "<$1|$2>"),
                        SearchType::Fixed(_) => unreachable!(),
                    };
                    assert_eq!(spliced, expected, "{search:?}");
                }
            }
        }
    }

    mod validate_search_result_correctness_tests {
        use super::super::validate_search_result_correctness;
        use crate::file_content::FileContentProvider;
        use crate::line_reader::LineEnding;
        use crate::search::{
            ByteRangeParams, FileSearcher, Line, ParsedDirConfig, ParsedSearchConfig, SearchResult,
            SearchResultWithReplacement, SearchType,
        };
        use fancy_regex::Regex as FancyRegex;
        use ignore::overrides::Override;
        use std::path::{Path, PathBuf};
        use std::sync::Arc;

        struct TestFileContentProvider {
            contents: Arc<String>,
            fail: bool,
        }

        impl FileContentProvider for TestFileContentProvider {
            fn read_to_string(&self, _path: &Path) -> anyhow::Result<Arc<String>> {
                if self.fail {
                    Err(anyhow::anyhow!("boom"))
                } else {
                    Ok(Arc::clone(&self.contents))
                }
            }
        }

        fn build_searcher(search: SearchType, replace: &str) -> FileSearcher {
            let search_config = ParsedSearchConfig {
                search,
                replace: replace.to_string(),
                multiline: true,
            };
            let dir_config = ParsedDirConfig {
                overrides: Override::empty(),
                root_dir: PathBuf::from("."),
                include_hidden: false,
                include_ignored: false,
            };
            FileSearcher::new(search_config, dir_config)
        }

        fn build_result(
            path: &Path,
            byte_start: usize,
            byte_end: usize,
            matched: &str,
            replacement: &str,
        ) -> SearchResultWithReplacement {
            let line = Line {
                content: matched.to_string(),
                line_ending: LineEnding::Lf,
            };
            let search_result = SearchResult::new_byte_range(ByteRangeParams {
                path: Some(path.to_path_buf()),
                lines: vec![(2, line)],
                match_start_in_first_line: 0,
                match_end_in_last_line: matched.len(),
                byte_start,
                byte_end,
                content: matched.to_string(),
                included: true,
            });
            SearchResultWithReplacement {
                search_result,
                replacement: replacement.to_string(),
                replace_result: None,
                preview_error: None,
            }
        }

        #[test]
        fn test_validate_search_result_correctness_advanced_regex_uses_haystack()
        -> anyhow::Result<()> {
            let haystack = "start\nmiddle\nend\n";
            let search = SearchType::PatternAdvanced(
                FancyRegex::new(r"(?<=start\n)middle(?=\nend)").unwrap(),
            );
            let replace = "REPLACED";
            let searcher = build_searcher(search, replace);
            let start = haystack.find("middle").unwrap();
            let end = start + "middle".len();
            let path = PathBuf::from("file.txt");
            let result = build_result(path.as_path(), start, end, "middle", replace);
            let provider = TestFileContentProvider {
                contents: Arc::new(haystack.to_string()),
                fail: false,
            };

            validate_search_result_correctness(&searcher, &[result], &provider)?;
            Ok(())
        }

        #[test]
        fn test_validate_search_result_correctness_returns_error_on_read_failure() {
            let haystack = "start\nmiddle\nend\n";
            let search = SearchType::PatternAdvanced(
                FancyRegex::new(r"(?<=start\n)middle(?=\nend)").unwrap(),
            );
            let replace = "REPLACED";
            let searcher = build_searcher(search, replace);
            let start = haystack.find("middle").unwrap();
            let end = start + "middle".len();
            let path = PathBuf::from("file.txt");
            let result = build_result(path.as_path(), start, end, "middle", replace);
            let provider = TestFileContentProvider {
                contents: Arc::new(haystack.to_string()),
                fail: true,
            };

            let err = validate_search_result_correctness(&searcher, &[result], &provider);
            assert!(err.is_err());
            assert!(
                err.unwrap_err()
                    .to_string()
                    .contains("Failed to read file for replacement validation")
            );
        }

        #[test]
        fn test_validate_search_result_correctness_returns_error_on_missing_match() {
            let haystack = "start\nmiddle\nend\n";
            let search = SearchType::PatternAdvanced(
                FancyRegex::new(r"(?<=start\n)middle(?=\nend)").unwrap(),
            );
            let replace = "REPLACED";
            let searcher = build_searcher(search, replace);
            let start = haystack.find("middle").unwrap();
            let end = start + "middle".len();
            let path = PathBuf::from("file.txt");
            let result = build_result(path.as_path(), start + 1, end + 1, "middle", replace);
            let provider = TestFileContentProvider {
                contents: Arc::new(haystack.to_string()),
                fail: false,
            };

            let err = validate_search_result_correctness(&searcher, &[result], &provider);
            assert!(err.is_err());
            assert!(
                err.unwrap_err()
                    .to_string()
                    .contains("Expected match at byte range for validation")
            );
        }
    }

    fn create_search_result_with_replacement(
        path: &str,
        line_number: usize,
        line: &str,
        line_ending: LineEnding,
        replacement: &str,
        included: bool,
        replace_result: Option<ReplaceResult>,
    ) -> SearchResultWithReplacement {
        // Replacement should NOT include line ending - replace_line_mode appends it
        SearchResultWithReplacement {
            search_result: SearchResult::new_line(
                Some(PathBuf::from(path)),
                line_number,
                line.to_string(),
                line_ending,
                included,
            ),
            replacement: replacement.to_string(),
            replace_result,
            preview_error: None,
        }
    }

    #[test]
    fn test_split_results_all_included() {
        let result1 = create_search_result_with_replacement(
            "file1.txt",
            1,
            "line1",
            LineEnding::Lf,
            "repl1",
            true,
            None,
        );
        let result2 = create_search_result_with_replacement(
            "file2.txt",
            2,
            "line2",
            LineEnding::Lf,
            "repl2",
            true,
            None,
        );
        let result3 = create_search_result_with_replacement(
            "file3.txt",
            3,
            "line3",
            LineEnding::Lf,
            "repl3",
            true,
            None,
        );

        let search_results = vec![result1.clone(), result2.clone(), result3.clone()];

        let (included, preview_errored, num_ignored) = replace::split_results(search_results);
        assert_eq!(num_ignored, 0);
        assert!(preview_errored.is_empty());
        assert_eq!(included, vec![result1, result2, result3]);
    }

    #[test]
    fn test_split_results_mixed() {
        let result1 = create_search_result_with_replacement(
            "file1.txt",
            1,
            "line1",
            LineEnding::Lf,
            "repl1",
            true,
            None,
        );
        let result2 = create_search_result_with_replacement(
            "file2.txt",
            2,
            "line2",
            LineEnding::Lf,
            "repl2",
            false,
            None,
        );
        let result3 = create_search_result_with_replacement(
            "file3.txt",
            3,
            "line3",
            LineEnding::Lf,
            "repl3",
            true,
            None,
        );
        let result4 = create_search_result_with_replacement(
            "file4.txt",
            4,
            "line4",
            LineEnding::Lf,
            "repl4",
            false,
            None,
        );

        let search_results = vec![result1.clone(), result2, result3.clone(), result4];

        let (included, preview_errored, num_ignored) = replace::split_results(search_results);
        assert_eq!(num_ignored, 2);
        assert!(preview_errored.is_empty());
        assert_eq!(included, vec![result1, result3]);
        assert!(included.iter().all(|r| r.search_result.included));
    }

    #[test]
    fn test_split_results_separates_preview_errors() {
        let mut normal = create_search_result_with_replacement(
            "file1.txt",
            1,
            "line1",
            LineEnding::Lf,
            "repl1",
            true,
            None,
        );
        normal.preview_error = None;

        let mut errored = create_search_result_with_replacement(
            "file2.txt",
            2,
            "line2",
            LineEnding::Lf,
            "",
            true,
            None,
        );
        errored.preview_error = Some("file unreadable".to_string());

        let excluded = create_search_result_with_replacement(
            "file3.txt",
            3,
            "line3",
            LineEnding::Lf,
            "repl3",
            false,
            None,
        );

        let search_results = vec![normal.clone(), errored.clone(), excluded];

        let (included, preview_errored, num_ignored) = replace::split_results(search_results);
        assert_eq!(num_ignored, 1);
        assert_eq!(included, vec![normal]);
        assert_eq!(preview_errored, vec![errored]);
    }

    #[test]
    fn test_replace_state_scroll_replacement_errors_up() {
        let mut state = ReplaceState {
            num_successes: 5,
            num_ignored: 2,
            errors: vec![
                create_search_result_with_replacement(
                    "file1.txt",
                    1,
                    "error1",
                    LineEnding::Lf,
                    "repl1",
                    true,
                    Some(ReplaceResult::Error("err1".to_string())),
                ),
                create_search_result_with_replacement(
                    "file2.txt",
                    2,
                    "error2",
                    LineEnding::Lf,
                    "repl2",
                    true,
                    Some(ReplaceResult::Error("err2".to_string())),
                ),
                create_search_result_with_replacement(
                    "file3.txt",
                    3,
                    "error3",
                    LineEnding::Lf,
                    "repl3",
                    true,
                    Some(ReplaceResult::Error("err3".to_string())),
                ),
            ],
            replacement_errors_pos: 1,
        };

        state.scroll_replacement_errors_up();
        assert_eq!(state.replacement_errors_pos, 0);

        state.scroll_replacement_errors_up();
        assert_eq!(state.replacement_errors_pos, 2);

        state.scroll_replacement_errors_up();
        assert_eq!(state.replacement_errors_pos, 1);
    }

    #[test]
    fn test_replace_state_scroll_replacement_errors_down() {
        let mut state = ReplaceState {
            num_successes: 5,
            num_ignored: 2,
            errors: vec![
                create_search_result_with_replacement(
                    "file1.txt",
                    1,
                    "error1",
                    LineEnding::Lf,
                    "repl1",
                    true,
                    Some(ReplaceResult::Error("err1".to_string())),
                ),
                create_search_result_with_replacement(
                    "file2.txt",
                    2,
                    "error2",
                    LineEnding::Lf,
                    "repl2",
                    true,
                    Some(ReplaceResult::Error("err2".to_string())),
                ),
                create_search_result_with_replacement(
                    "file3.txt",
                    3,
                    "error3",
                    LineEnding::Lf,
                    "repl3",
                    true,
                    Some(ReplaceResult::Error("err3".to_string())),
                ),
            ],
            replacement_errors_pos: 1,
        };

        state.scroll_replacement_errors_down();
        assert_eq!(state.replacement_errors_pos, 2);

        state.scroll_replacement_errors_down();
        assert_eq!(state.replacement_errors_pos, 0);

        state.scroll_replacement_errors_down();
        assert_eq!(state.replacement_errors_pos, 1);
    }

    #[test]
    fn test_replace_state_handle_command_results() {
        let mut state = ReplaceState {
            num_successes: 5,
            num_ignored: 2,
            errors: vec![
                create_search_result_with_replacement(
                    "file1.txt",
                    1,
                    "error1",
                    LineEnding::Lf,
                    "repl1",
                    true,
                    Some(ReplaceResult::Error("err1".to_string())),
                ),
                create_search_result_with_replacement(
                    "file2.txt",
                    2,
                    "error2",
                    LineEnding::Lf,
                    "repl2",
                    true,
                    Some(ReplaceResult::Error("err2".to_string())),
                ),
            ],
            replacement_errors_pos: 0,
        };

        let result = state.handle_command_results(CommandResults::ScrollErrorsDown);
        assert!(matches!(result, EventHandlingResult::Rerender));
        assert_eq!(state.replacement_errors_pos, 1);

        let result = state.handle_command_results(CommandResults::ScrollErrorsUp);
        assert!(matches!(result, EventHandlingResult::Rerender));
        assert_eq!(state.replacement_errors_pos, 0);

        let result = state.handle_command_results(CommandResults::Quit);
        assert!(matches!(result, EventHandlingResult::Exit(None)));
    }

    #[test]
    fn test_calculate_statistics_all_success() {
        let results = vec![
            create_search_result_with_replacement(
                "file1.txt",
                1,
                "line1",
                LineEnding::Lf,
                "repl1",
                true,
                Some(ReplaceResult::Success),
            ),
            create_search_result_with_replacement(
                "file2.txt",
                2,
                "line2",
                LineEnding::Lf,
                "repl2",
                true,
                Some(ReplaceResult::Success),
            ),
            create_search_result_with_replacement(
                "file3.txt",
                3,
                "line3",
                LineEnding::Lf,
                "repl3",
                true,
                Some(ReplaceResult::Success),
            ),
        ];

        let stats = crate::replace::calculate_statistics(results);
        assert_eq!(stats.num_successes, 3);
        assert_eq!(stats.errors.len(), 0);
    }

    #[test]
    fn test_calculate_statistics_with_errors() {
        let error_result = create_search_result_with_replacement(
            "file2.txt",
            2,
            "line2",
            LineEnding::Lf,
            "repl2",
            true,
            Some(ReplaceResult::Error("test error".to_string())),
        );
        let results = vec![
            create_search_result_with_replacement(
                "file1.txt",
                1,
                "line1",
                LineEnding::Lf,
                "repl1",
                true,
                Some(ReplaceResult::Success),
            ),
            error_result.clone(),
            create_search_result_with_replacement(
                "file3.txt",
                3,
                "line3",
                LineEnding::Lf,
                "repl3",
                true,
                Some(ReplaceResult::Success),
            ),
        ];

        let stats = crate::replace::calculate_statistics(results);
        assert_eq!(stats.num_successes, 2);
        assert_eq!(stats.errors.len(), 1);
        assert_eq!(
            stats.errors[0].search_result.path,
            error_result.search_result.path
        );
    }

    #[test]
    fn test_calculate_statistics_with_none_results() {
        let results = vec![
            create_search_result_with_replacement(
                "file1.txt",
                1,
                "line1",
                LineEnding::Lf,
                "repl1",
                true,
                Some(ReplaceResult::Success),
            ),
            create_search_result_with_replacement(
                "file2.txt",
                2,
                "line2",
                LineEnding::Lf,
                "repl2",
                true,
                None,
            ), // This should be treated as an error
            create_search_result_with_replacement(
                "file3.txt",
                3,
                "line3",
                LineEnding::Lf,
                "repl3",
                true,
                Some(ReplaceResult::Success),
            ),
        ];

        let stats = crate::replace::calculate_statistics(results);
        assert_eq!(stats.num_successes, 2);
        assert_eq!(stats.errors.len(), 1);
        assert_eq!(
            stats.errors[0].search_result.path,
            Some(PathBuf::from("file2.txt"))
        );
        assert_eq!(
            stats.errors[0].replace_result,
            Some(ReplaceResult::Error(
                "Failed to find search result in file".to_owned()
            ))
        );
    }

    #[test]
    fn test_calculate_statistics_with_preview_error_converted() {
        let mut preview_errored = create_search_result_with_replacement(
            "file1.txt",
            1,
            "line1",
            LineEnding::Lf,
            "",
            true,
            None,
        );
        preview_errored.preview_error = Some("file unreadable".to_string());

        // Simulate what spawn_replace_included does: move preview_error into replace_result
        let error = preview_errored.preview_error.take().unwrap();
        preview_errored.replace_result = Some(ReplaceResult::Error(error));

        let success = create_search_result_with_replacement(
            "file2.txt",
            2,
            "line2",
            LineEnding::Lf,
            "repl2",
            true,
            Some(ReplaceResult::Success),
        );

        let stats = crate::replace::calculate_statistics(vec![preview_errored, success]);
        assert_eq!(stats.num_successes, 1);
        assert_eq!(stats.errors.len(), 1);
        assert_eq!(
            stats.errors[0].replace_result,
            Some(ReplaceResult::Error("file unreadable".to_string()))
        );
    }

    fn create_test_file(temp_dir: &TempDir, name: &str, content: &str) -> PathBuf {
        let file_path = temp_dir.path().join(name);
        std::fs::write(&file_path, content).unwrap();
        file_path
    }

    fn assert_file_content(file_path: &Path, expected_content: &str) {
        let content = std::fs::read_to_string(file_path).unwrap();
        assert_eq!(content, expected_content);
    }

    fn fixed_search(pattern: &str) -> SearchType {
        SearchType::Fixed(pattern.to_string())
    }

    fn regex_search(pattern: &str) -> SearchType {
        SearchType::Pattern(Regex::new(pattern).unwrap())
    }

    // Tests for replace_in_file
    #[test]
    fn test_replace_in_file_success() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = create_test_file(
            &temp_dir,
            "test.txt",
            "line 1\nold text\nline 3\nold text\nline 5\n",
        );

        // Create search results
        let mut results = vec![
            create_search_result_with_replacement(
                file_path.to_str().unwrap(),
                2,
                "old text",
                LineEnding::Lf,
                "new text",
                true,
                None,
            ),
            create_search_result_with_replacement(
                file_path.to_str().unwrap(),
                4,
                "old text",
                LineEnding::Lf,
                "new text",
                true,
                None,
            ),
        ];

        // Perform replacement
        let result = replace_in_file(&mut results);
        assert!(result.is_ok());

        // Verify replacements were marked as successful
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
        assert_eq!(results[1].replace_result, Some(ReplaceResult::Success));

        // Verify file content
        assert_file_content(&file_path, "line 1\nnew text\nline 3\nnew text\nline 5\n");
    }

    #[test]
    fn test_replace_in_file_success_no_final_newline() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = create_test_file(
            &temp_dir,
            "test.txt",
            "line 1\nold text\nline 3\nold text\nline 5",
        );

        // Create search results
        let mut results = vec![
            create_search_result_with_replacement(
                file_path.to_str().unwrap(),
                2,
                "old text",
                LineEnding::Lf,
                "new text",
                true,
                None,
            ),
            create_search_result_with_replacement(
                file_path.to_str().unwrap(),
                4,
                "old text",
                LineEnding::Lf,
                "new text",
                true,
                None,
            ),
        ];

        // Perform replacement
        let result = replace_in_file(&mut results);
        assert!(result.is_ok());

        // Verify replacements were marked as successful
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
        assert_eq!(results[1].replace_result, Some(ReplaceResult::Success));

        // Verify file content
        let new_content = std::fs::read_to_string(&file_path).unwrap();
        assert_eq!(new_content, "line 1\nnew text\nline 3\nnew text\nline 5");
    }

    #[test]
    fn test_replace_in_file_success_windows_newlines() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = create_test_file(
            &temp_dir,
            "test.txt",
            "line 1\r\nold text\r\nline 3\r\nold text\r\nline 5\r\n",
        );

        // Create search results
        let mut results = vec![
            create_search_result_with_replacement(
                file_path.to_str().unwrap(),
                2,
                "old text",
                LineEnding::CrLf,
                "new text",
                true,
                None,
            ),
            create_search_result_with_replacement(
                file_path.to_str().unwrap(),
                4,
                "old text",
                LineEnding::CrLf,
                "new text",
                true,
                None,
            ),
        ];

        // Perform replacement
        let result = replace_in_file(&mut results);
        assert!(result.is_ok());

        // Verify replacements were marked as successful
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
        assert_eq!(results[1].replace_result, Some(ReplaceResult::Success));

        // Verify file content
        let new_content = std::fs::read_to_string(&file_path).unwrap();
        assert_eq!(
            new_content,
            "line 1\r\nnew text\r\nline 3\r\nnew text\r\nline 5\r\n"
        );
    }

    #[test]
    fn test_replace_in_file_success_mixed_newlines() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = create_test_file(
            &temp_dir,
            "test.txt",
            "\n\r\nline 1\nold text\r\nline 3\nline 4\r\nline 5\r\n\n\n",
        );

        // Create search results
        let mut results = vec![
            create_search_result_with_replacement(
                file_path.to_str().unwrap(),
                4,
                "old text",
                LineEnding::CrLf,
                "new text",
                true,
                None,
            ),
            create_search_result_with_replacement(
                file_path.to_str().unwrap(),
                7,
                "line 5",
                LineEnding::CrLf,
                "updated line 5",
                true,
                None,
            ),
        ];

        // Perform replacement
        let result = replace_in_file(&mut results);
        assert!(result.is_ok());

        // Verify replacements were marked as successful
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
        assert_eq!(results[1].replace_result, Some(ReplaceResult::Success));

        // Verify file content
        let new_content = std::fs::read_to_string(&file_path).unwrap();
        assert_eq!(
            new_content,
            "\n\r\nline 1\nnew text\r\nline 3\nline 4\r\nupdated line 5\r\n\n\n"
        );
    }

    #[test]
    fn test_replace_in_file_mixed_encoding_lines() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = temp_dir.path().join("mixed.txt");
        // UTF-8 line followed by Windows-1252 lines
        std::fs::write(
            &file_path,
            [
                "mini été\n".as_bytes(),
                b"mini \xe9tait\n",
                b"autre mini\n",
                b"mini \xe9t\xe9\n",
            ]
            .concat(),
        )
        .unwrap();
        let path = file_path.to_str().unwrap();

        let mut results = vec![
            create_search_result_with_replacement(
                path,
                1,
                "mini été",
                LineEnding::Lf,
                "maxi été",
                true,
                None,
            ),
            create_search_result_with_replacement(
                path,
                2,
                "mini était",
                LineEnding::Lf,
                "maxi était",
                true,
                None,
            ),
            // The file contains UTF-8, so ASCII lines are treated as UTF-8 as before
            create_search_result_with_replacement(
                path,
                3,
                "autre mini",
                LineEnding::Lf,
                "autre déjà",
                true,
                None,
            ),
            // Not representable in the encoding of the line
            create_search_result_with_replacement(
                path,
                4,
                "mini été",
                LineEnding::Lf,
                "世界 été",
                true,
                None,
            ),
        ];

        let result = replace_in_file(&mut results);
        assert!(result.is_ok());
        assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
        assert_eq!(results[1].replace_result, Some(ReplaceResult::Success));
        assert_eq!(results[2].replace_result, Some(ReplaceResult::Success));
        assert!(matches!(
            &results[3].replace_result,
            Some(ReplaceResult::Error(e)) if e.contains("can't be represented")
        ));
        assert_eq!(
            std::fs::read(&file_path).unwrap(),
            [
                "maxi été\n".as_bytes(),
                b"maxi \xe9tait\n",
                "autre déjà\n".as_bytes(),
                b"mini \xe9t\xe9\n",
            ]
            .concat()
        );
    }

    #[test]
    fn test_replace_in_file_non_utf8_ascii_line_non_ascii_replacement() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = temp_dir.path().join("latin1.txt");
        std::fs::write(&file_path, b"mini \xe9tait\nmini\n").unwrap();

        let mut results = vec![create_search_result_with_replacement(
            file_path.to_str().unwrap(),
            2,
            "mini",
            LineEnding::Lf,
            "été",
            true,
            None,
        )];

        let result = replace_in_file(&mut results);
        assert!(result.is_ok());
        assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
        // The replacement must be encoded as Windows-1252 to match the rest of the file
        assert_eq!(
            std::fs::read(&file_path).unwrap(),
            b"mini \xe9tait\n\xe9t\xe9\n"
        );
    }

    #[test]
    fn test_replace_in_file_utf8_ascii_line_non_ascii_replacement() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = create_test_file(&temp_dir, "test.txt", "mini\nétait\n");

        let mut results = vec![create_search_result_with_replacement(
            file_path.to_str().unwrap(),
            1,
            "mini",
            LineEnding::Lf,
            "été",
            true,
            None,
        )];

        let result = replace_in_file(&mut results);
        assert!(result.is_ok());
        assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
        assert_file_content(&file_path, "été\nétait\n");
    }

    #[test]
    fn test_replace_in_file_non_utf8_line_changed() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = temp_dir.path().join("latin1.txt");
        std::fs::write(&file_path, b"mini \xe9tait\n").unwrap();

        let mut results = vec![create_search_result_with_replacement(
            file_path.to_str().unwrap(),
            1,
            "mini etait",
            LineEnding::Lf,
            "maxi etait",
            true,
            None,
        )];

        let result = replace_in_file(&mut results);
        assert!(result.is_ok());
        assert_eq!(
            results[0].replace_result,
            Some(ReplaceResult::Error(
                crate::replace::FILE_CHANGED_ERROR.to_owned()
            ))
        );
        assert_eq!(std::fs::read(&file_path).unwrap(), b"mini \xe9tait\n");
    }

    #[test]
    fn test_replace_in_file_line_mismatch() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = create_test_file(&temp_dir, "test.txt", "line 1\nactual text\nline 3\n");

        // Create search result with mismatching line
        let mut results = vec![create_search_result_with_replacement(
            file_path.to_str().unwrap(),
            2,
            "expected text",
            LineEnding::Lf,
            "new text",
            true,
            None,
        )];

        // Perform replacement
        let result = replace_in_file(&mut results);
        assert!(result.is_ok());

        // Verify replacement was marked as error
        assert_eq!(
            results[0].replace_result,
            Some(ReplaceResult::Error(
                crate::replace::FILE_CHANGED_ERROR.to_owned()
            ))
        );

        // Verify file content is unchanged
        let new_content = std::fs::read_to_string(&file_path).unwrap();
        assert_eq!(new_content, "line 1\nactual text\nline 3\n");
    }

    #[test]
    fn test_replace_in_file_nonexistent_file() {
        let mut results = vec![create_search_result_with_replacement(
            "/nonexistent/path/file.txt",
            1,
            "old",
            LineEnding::Lf,
            "new",
            true,
            None,
        )];

        let result = replace_in_file(&mut results);
        assert!(result.is_err());
    }

    #[test]
    fn test_replace_directory_errors() {
        let mut results = vec![create_search_result_with_replacement(
            "/",
            0,
            "foo",
            LineEnding::Lf,
            "bar",
            true,
            None,
        )];

        let result = replace_in_file(&mut results);
        assert!(result.is_err());
    }

    // Tests for replace_in_memory
    #[test]
    fn test_replace_in_memory() {
        let temp_dir = TempDir::new().unwrap();

        // Test with fixed string
        let file_path = create_test_file(
            &temp_dir,
            "test.txt",
            "This is a test.\nIt contains search_term that should be replaced.\nMultiple lines with search_term here.",
        );

        let result = replace_in_memory(&file_path, &fixed_search("search_term"), "replacement");
        assert!(result.is_ok());
        assert!(result.unwrap()); // Should return true for modifications

        assert_file_content(
            &file_path,
            "This is a test.\nIt contains replacement that should be replaced.\nMultiple lines with replacement here.",
        );

        // Test with regex pattern
        let regex_path = create_test_file(
            &temp_dir,
            "regex_test.txt",
            "Number: 123, Code: 456, ID: 789",
        );

        let result = replace_in_memory(&regex_path, &regex_search(r"\d{3}"), "XXX");
        assert!(result.is_ok());
        assert!(result.unwrap());

        assert_file_content(&regex_path, "Number: XXX, Code: XXX, ID: XXX");
    }

    #[test]
    fn test_replace_in_memory_no_match() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = create_test_file(
            &temp_dir,
            "no_match.txt",
            "This is a test file with no matches.",
        );

        let result = replace_in_memory(&file_path, &fixed_search("nonexistent"), "replacement");
        assert!(result.is_ok());
        assert!(!result.unwrap()); // Should return false for no modifications

        // Verify file content unchanged
        assert_file_content(&file_path, "This is a test file with no matches.");
    }

    #[test]
    fn test_replace_in_memory_empty_file() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = create_test_file(&temp_dir, "empty.txt", "");

        let result = replace_in_memory(&file_path, &fixed_search("anything"), "replacement");
        assert!(result.is_ok());
        assert!(!result.unwrap());

        // Verify file still empty
        assert_file_content(&file_path, "");
    }

    #[test]
    fn test_replace_in_memory_nonexistent_file() {
        let result = replace_in_memory(
            Path::new("/nonexistent/path/file.txt"),
            &fixed_search("test"),
            "replacement",
        );
        assert!(result.is_err());
    }

    // Tests for replace_chunked
    #[test]
    fn test_replace_chunked() {
        let temp_dir = TempDir::new().unwrap();

        // Test with fixed string
        let file_path = create_test_file(
            &temp_dir,
            "test.txt",
            "This is line one.\nThis contains search_pattern to replace.\nAnother line with search_pattern here.\nFinal line.",
        );

        let result =
            replace_line_by_line(&file_path, &fixed_search("search_pattern"), "replacement");
        assert!(result.is_ok());
        assert!(result.unwrap()); // Check that replacement happened

        assert_file_content(
            &file_path,
            "This is line one.\nThis contains replacement to replace.\nAnother line with replacement here.\nFinal line.",
        );

        // Test with regex pattern
        let regex_path = create_test_file(
            &temp_dir,
            "regex.txt",
            "Line with numbers: 123 and 456.\nAnother line with 789.",
        );

        let result = replace_line_by_line(&regex_path, &regex_search(r"\d{3}"), "XXX");
        assert!(result.is_ok());
        assert!(result.unwrap());

        assert_file_content(
            &regex_path,
            "Line with numbers: XXX and XXX.\nAnother line with XXX.",
        );
    }

    #[test]
    fn test_replace_chunked_no_match() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = create_test_file(
            &temp_dir,
            "test.txt",
            "This is a test file with no matching patterns.",
        );

        let result = replace_line_by_line(&file_path, &fixed_search("nonexistent"), "replacement");
        assert!(result.is_ok());
        assert!(!result.unwrap());

        // Verify file content unchanged
        assert_file_content(&file_path, "This is a test file with no matching patterns.");
    }

    #[test]
    fn test_replace_chunked_empty_file() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = create_test_file(&temp_dir, "empty.txt", "");

        let result = replace_line_by_line(&file_path, &fixed_search("anything"), "replacement");
        assert!(result.is_ok());
        assert!(!result.unwrap());

        // Verify file still empty
        assert_file_content(&file_path, "");
    }

    #[test]
    fn test_replace_chunked_nonexistent_file() {
        let result = replace_line_by_line(
            Path::new("/nonexistent/path/file.txt"),
            &fixed_search("test"),
            "replacement",
        );
        assert!(result.is_err());
    }

    // Tests for replace_all_in_file
    #[test]
    fn test_replace_all_in_file() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = create_test_file(
            &temp_dir,
            "test.txt",
            "This is a test file.\nIt has some content to replace.\nThe word replace should be replaced.",
        );

        let result = replace_all_in_file(&file_path, &fixed_search("replace"), "modify", false);
        assert!(result.is_ok());
        assert!(result.unwrap());

        assert_file_content(
            &file_path,
            "This is a test file.\nIt has some content to modify.\nThe word modify should be modifyd.",
        );
    }

    #[test]
    fn test_unicode_in_file() {
        let mut temp_file = NamedTempFile::new().unwrap();
        writeln!(temp_file, "Line with Greek: αβγδε").unwrap();
        write!(temp_file, "Line with Emoji: 😀 🚀 🌍\r\n").unwrap();
        write!(temp_file, "Line with Arabic: مرحبا بالعالم").unwrap();
        temp_file.flush().unwrap();

        let search = SearchType::Pattern(Regex::new(r"\p{Greek}+").unwrap());
        let replacement = "GREEK";
        let results = search_file(temp_file.path(), &search, false)
            .unwrap()
            .into_iter()
            .filter_map(|r| add_replacement(r, &search, replacement))
            .collect::<Vec<_>>();

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].replacement, "Line with Greek: GREEK");

        let search = SearchType::Pattern(Regex::new(r"🚀").unwrap());
        let replacement = "ROCKET";
        let results = search_file(temp_file.path(), &search, false)
            .unwrap()
            .into_iter()
            .filter_map(|r| add_replacement(r, &search, replacement))
            .collect::<Vec<_>>();

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].replacement, "Line with Emoji: 😀 ROCKET 🌍");
        let (_, line_ending) = line_content(&results[0].search_result);
        assert_eq!(line_ending, LineEnding::CrLf);
    }

    mod search_file_tests {
        use super::*;
        use fancy_regex::Regex as FancyRegex;
        use regex::Regex;
        use std::io::Write;
        use tempfile::NamedTempFile;

        #[test]
        fn test_search_file_simple_match() {
            let mut temp_file = NamedTempFile::new().unwrap();
            writeln!(temp_file, "line 1").unwrap();
            writeln!(temp_file, "search target").unwrap();
            writeln!(temp_file, "line 3").unwrap();
            temp_file.flush().unwrap();

            let search = fixed_search("search");
            let replacement = "replace";
            let results = search_file(temp_file.path(), &search, false)
                .unwrap()
                .into_iter()
                .filter_map(|r| add_replacement(r, &search, replacement))
                .collect::<Vec<_>>();

            assert_eq!(results.len(), 1);
            assert_eq!(results[0].search_result.start_line_number(), 2);
            let (content, _) = line_content(&results[0].search_result);
            assert_eq!(content, "search target");
            assert_eq!(results[0].replacement, "replace target");
            assert!(results[0].search_result.included);
        }

        #[test]
        fn test_search_file_multiple_matches() {
            let mut temp_file = NamedTempFile::new().unwrap();
            writeln!(temp_file, "test line 1").unwrap();
            writeln!(temp_file, "test line 2").unwrap();
            writeln!(temp_file, "no match here").unwrap();
            writeln!(temp_file, "test line 4").unwrap();
            temp_file.flush().unwrap();

            let search = fixed_search("test");
            let replacement = "replaced";
            let results = search_file(temp_file.path(), &search, false)
                .unwrap()
                .into_iter()
                .filter_map(|r| add_replacement(r, &search, replacement))
                .collect::<Vec<_>>();

            assert_eq!(results.len(), 3);
            assert_eq!(results[0].search_result.start_line_number(), 1);
            assert_eq!(results[0].replacement, "replaced line 1");
            assert_eq!(results[1].search_result.start_line_number(), 2);
            assert_eq!(results[1].replacement, "replaced line 2");
            assert_eq!(results[2].search_result.start_line_number(), 4);
            assert_eq!(results[2].replacement, "replaced line 4");
        }

        #[test]
        fn test_search_file_no_matches() {
            let mut temp_file = NamedTempFile::new().unwrap();
            writeln!(temp_file, "line 1").unwrap();
            writeln!(temp_file, "line 2").unwrap();
            writeln!(temp_file, "line 3").unwrap();
            temp_file.flush().unwrap();

            let search = SearchType::Fixed("nonexistent".to_string());
            let replacement = "replace";
            let results = search_file(temp_file.path(), &search, false)
                .unwrap()
                .into_iter()
                .filter_map(|r| add_replacement(r, &search, replacement))
                .collect::<Vec<_>>();

            assert_eq!(results.len(), 0);
        }

        #[test]
        fn test_search_file_regex_pattern() {
            let mut temp_file = NamedTempFile::new().unwrap();
            writeln!(temp_file, "number: 123").unwrap();
            writeln!(temp_file, "text without numbers").unwrap();
            writeln!(temp_file, "another number: 456").unwrap();
            temp_file.flush().unwrap();

            let search = SearchType::Pattern(Regex::new(r"\d+").unwrap());
            let replacement = "XXX";
            let results = search_file(temp_file.path(), &search, false)
                .unwrap()
                .into_iter()
                .filter_map(|r| add_replacement(r, &search, replacement))
                .collect::<Vec<_>>();

            assert_eq!(results.len(), 2);
            assert_eq!(results[0].replacement, "number: XXX");
            assert_eq!(results[1].replacement, "another number: XXX");
        }

        #[test]
        fn test_search_file_advanced_regex_pattern() {
            let mut temp_file = NamedTempFile::new().unwrap();
            writeln!(temp_file, "123abc456").unwrap();
            writeln!(temp_file, "abc").unwrap();
            writeln!(temp_file, "789xyz123").unwrap();
            writeln!(temp_file, "no match").unwrap();
            temp_file.flush().unwrap();

            // Positive lookbehind and lookahead
            let search =
                SearchType::PatternAdvanced(FancyRegex::new(r"(?<=\d{3})abc(?=\d{3})").unwrap());
            let replacement = "REPLACED";
            let results = search_file(temp_file.path(), &search, false)
                .unwrap()
                .into_iter()
                .filter_map(|r| add_replacement(r, &search, replacement))
                .collect::<Vec<_>>();

            assert_eq!(results.len(), 1);
            assert_eq!(results[0].replacement, "123REPLACED456");
            assert_eq!(results[0].search_result.start_line_number(), 1);
        }

        #[test]
        fn test_search_file_empty_search() {
            let mut temp_file = NamedTempFile::new().unwrap();
            writeln!(temp_file, "some content").unwrap();
            temp_file.flush().unwrap();

            let search = SearchType::Fixed("".to_string());
            let replacement = "replace";
            let results = search_file(temp_file.path(), &search, false)
                .unwrap()
                .into_iter()
                .filter_map(|r| add_replacement(r, &search, replacement))
                .collect::<Vec<_>>();

            assert_eq!(results.len(), 0);
        }

        #[test]
        fn test_search_file_preserves_line_endings() {
            let mut temp_file = NamedTempFile::new().unwrap();
            write!(temp_file, "line1\nline2\r\nline3").unwrap();
            temp_file.flush().unwrap();

            let search = SearchType::Fixed("line".to_string());
            let replacement = "X";
            let results = search_file(temp_file.path(), &search, false)
                .unwrap()
                .into_iter()
                .filter_map(|r| add_replacement(r, &search, replacement))
                .collect::<Vec<_>>();

            assert_eq!(results.len(), 3);
            let (_, le0) = line_content(&results[0].search_result);
            assert_eq!(le0, LineEnding::Lf);
            let (_, le1) = line_content(&results[1].search_result);
            assert_eq!(le1, LineEnding::CrLf);
            let (_, le2) = line_content(&results[2].search_result);
            assert_eq!(le2, LineEnding::None);
        }

        #[test]
        fn test_search_file_nonexistent() {
            let nonexistent_path = PathBuf::from("/this/file/does/not/exist.txt");
            let search = fixed_search("test");
            let results = search_file(&nonexistent_path, &search, false);
            assert!(results.is_err());
        }

        #[test]
        fn test_search_file_unicode_content() {
            let mut temp_file = NamedTempFile::new().unwrap();
            writeln!(temp_file, "Hello 世界!").unwrap();
            writeln!(temp_file, "Здравствуй мир!").unwrap();
            writeln!(temp_file, "🚀 Rocket").unwrap();
            temp_file.flush().unwrap();

            let search = SearchType::Fixed("世界".to_string());
            let replacement = "World";
            let results = search_file(temp_file.path(), &search, false)
                .unwrap()
                .into_iter()
                .filter_map(|r| add_replacement(r, &search, replacement))
                .collect::<Vec<_>>();

            assert_eq!(results.len(), 1);
            assert_eq!(results[0].replacement, "Hello World!");
        }

        #[test]
        fn test_search_file_with_binary_content() {
            let mut temp_file = NamedTempFile::new().unwrap();
            // Write some binary data (null bytes and other control characters)
            let binary_data = [0x00, 0x01, 0x02, 0xFF, 0xFE];
            temp_file.write_all(&binary_data).unwrap();
            temp_file.flush().unwrap();

            let search = fixed_search("test");
            let replacement = "replace";
            let results = search_file(temp_file.path(), &search, false)
                .unwrap()
                .into_iter()
                .filter_map(|r| add_replacement(r, &search, replacement))
                .collect::<Vec<_>>();

            assert_eq!(results.len(), 0);
        }

        #[test]
        fn test_search_file_non_utf8_encoding() {
            let mut temp_file = NamedTempFile::new().unwrap();
            // "mini était" in Windows-1252, as in https://github.com/thomasschafer/scooter/issues/433
            temp_file.write_all(b"mini \xe9tait\nmini etait\n").unwrap();
            temp_file.flush().unwrap();

            let search = fixed_search("mini");
            let results = search_file(temp_file.path(), &search, false).unwrap();

            assert_eq!(results.len(), 2);
            assert_eq!(line_content(&results[0]).0, "mini était");
            assert_eq!(line_content(&results[1]).0, "mini etait");

            let search = fixed_search("é");
            let results = search_file(temp_file.path(), &search, false).unwrap();
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].start_line_number(), 1);
        }

        #[test]
        fn test_search_file_non_utf8_encoding_multiline() {
            let mut temp_file = NamedTempFile::new().unwrap();
            temp_file.write_all(b"mini \xe9tait\nmini").unwrap();
            temp_file.flush().unwrap();

            let search = fixed_search("était\nmini");
            let results = search_file(temp_file.path(), &search, true).unwrap();

            assert_eq!(results.len(), 1);
            assert_eq!(results[0].content.matched_text(), "était\nmini");
        }

        #[test]
        fn test_search_file_utf16_skipped() {
            let mut temp_file = NamedTempFile::new().unwrap();
            let mut bytes = vec![0xFF, 0xFE];
            bytes.extend("mini\n".encode_utf16().flat_map(u16::to_le_bytes));
            temp_file.write_all(&bytes).unwrap();
            temp_file.flush().unwrap();

            let search = fixed_search("mini");
            let results = search_file(temp_file.path(), &search, false).unwrap();
            assert!(results.is_empty());
        }

        #[test]
        fn test_search_file_large_content() {
            let mut temp_file = NamedTempFile::new().unwrap();

            // Write a large file with search targets scattered throughout
            for i in 0..1000 {
                if i % 100 == 0 {
                    writeln!(temp_file, "target line {i}").unwrap();
                } else {
                    writeln!(temp_file, "normal line {i}").unwrap();
                }
            }
            temp_file.flush().unwrap();

            let search = SearchType::Fixed("target".to_string());
            let replacement = "found";
            let results = search_file(temp_file.path(), &search, false)
                .unwrap()
                .into_iter()
                .filter_map(|r| add_replacement(r, &search, replacement))
                .collect::<Vec<_>>();

            assert_eq!(results.len(), 10); // Lines 0, 100, 200, ..., 900
            assert_eq!(results[0].search_result.start_line_number(), 1); // 1-indexed
            assert_eq!(results[1].search_result.start_line_number(), 101);
            assert_eq!(results[9].search_result.start_line_number(), 901);
        }
    }

    mod replace_if_match_tests {
        use crate::validation::SearchConfig;

        use super::*;

        mod test_helpers {
            use crate::{
                search::ParsedSearchConfig,
                validation::{
                    SearchConfig, SimpleErrorHandler, ValidationResult,
                    validate_search_configuration,
                },
            };

            pub fn must_parse_search_config(search_config: SearchConfig<'_>) -> ParsedSearchConfig {
                let mut error_handler = SimpleErrorHandler::new();
                let (search_config, _dir_config) =
                    match validate_search_configuration(search_config, None, &mut error_handler)
                        .unwrap()
                    {
                        ValidationResult::Success(search_config) => search_config,
                        ValidationResult::ValidationErrors => {
                            panic!("{}", error_handler.errors_str().unwrap());
                        }
                    };
                search_config
            }
        }

        mod fixed_string_tests {
            use super::*;

            mod whole_word_true_match_case_true {

                use super::*;

                #[test]
                fn test_basic_replacement() {
                    let search_config = SearchConfig {
                        search_text: "world",
                        fixed_strings: true,
                        match_whole_word: true,
                        match_case: true,
                        replacement_text: "earth",
                        advanced_regex: false,
                        multiline: false,
                        interpret_escape_sequences: false,
                    };
                    let parsed = test_helpers::must_parse_search_config(search_config);

                    assert_eq!(
                        replace_all_if_match("hello world", &parsed.search, &parsed.replace),
                        Some("hello earth".to_string())
                    );
                }

                #[test]
                fn test_case_sensitivity() {
                    let search_config = SearchConfig {
                        search_text: "world",
                        fixed_strings: true,
                        match_whole_word: true,
                        match_case: true,
                        replacement_text: "earth",
                        advanced_regex: false,
                        multiline: false,
                        interpret_escape_sequences: false,
                    };
                    let parsed = test_helpers::must_parse_search_config(search_config);

                    assert_eq!(
                        replace_all_if_match("hello WORLD", &parsed.search, &parsed.replace),
                        None
                    );
                }

                #[test]
                fn test_word_boundaries() {
                    let search_config = SearchConfig {
                        search_text: "world",
                        fixed_strings: true,
                        match_whole_word: true,
                        match_case: true,
                        replacement_text: "earth",
                        advanced_regex: false,
                        multiline: false,
                        interpret_escape_sequences: false,
                    };
                    let parsed = test_helpers::must_parse_search_config(search_config);

                    assert_eq!(
                        replace_all_if_match("worldwide", &parsed.search, &parsed.replace),
                        None
                    );
                }
            }

            mod whole_word_true_match_case_false {
                use super::*;

                #[test]
                fn test_basic_replacement() {
                    let search_config = SearchConfig {
                        search_text: "world",
                        fixed_strings: true,
                        match_whole_word: true,
                        match_case: false,
                        replacement_text: "earth",
                        advanced_regex: false,
                        multiline: false,
                        interpret_escape_sequences: false,
                    };
                    let parsed = test_helpers::must_parse_search_config(search_config);

                    assert_eq!(
                        replace_all_if_match("hello world", &parsed.search, &parsed.replace),
                        Some("hello earth".to_string())
                    );
                }

                #[test]
                fn test_case_insensitivity() {
                    let search_config = SearchConfig {
                        search_text: "world",
                        fixed_strings: true,
                        match_whole_word: true,
                        match_case: false,
                        replacement_text: "earth",
                        advanced_regex: false,
                        multiline: false,
                        interpret_escape_sequences: false,
                    };
                    let parsed = test_helpers::must_parse_search_config(search_config);

                    assert_eq!(
                        replace_all_if_match("hello WORLD", &parsed.search, &parsed.replace),
                        Some("hello earth".to_string())
                    );
                }

                #[test]
                fn test_word_boundaries() {
                    let search_config = SearchConfig {
                        search_text: "world",
                        fixed_strings: true,
                        match_whole_word: true,
                        match_case: false,
                        replacement_text: "earth",
                        advanced_regex: false,
                        multiline: false,
                        interpret_escape_sequences: false,
                    };
                    let parsed = test_helpers::must_parse_search_config(search_config);

                    assert_eq!(
                        replace_all_if_match("worldwide", &parsed.search, &parsed.replace),
                        None
                    );
                }

                #[test]
                fn test_unicode() {
                    let search_config = SearchConfig {
                        search_text: "café",
                        fixed_strings: true,
                        match_whole_word: true,
                        match_case: false,
                        replacement_text: "restaurant",
                        advanced_regex: false,
                        multiline: false,
                        interpret_escape_sequences: false,
                    };
                    let parsed = test_helpers::must_parse_search_config(search_config);

                    assert_eq!(
                        replace_all_if_match("Hello CAFÉ table", &parsed.search, &parsed.replace),
                        Some("Hello restaurant table".to_string())
                    );
                }
            }

            mod whole_word_false_match_case_true {
                use super::*;

                #[test]
                fn test_basic_replacement() {
                    let search_config = SearchConfig {
                        search_text: "world",
                        fixed_strings: true,
                        match_whole_word: false,
                        match_case: true,
                        replacement_text: "earth",
                        advanced_regex: false,
                        multiline: false,
                        interpret_escape_sequences: false,
                    };
                    let parsed = test_helpers::must_parse_search_config(search_config);

                    assert_eq!(
                        replace_all_if_match("hello world", &parsed.search, &parsed.replace),
                        Some("hello earth".to_string())
                    );
                }

                #[test]
                fn test_case_sensitivity() {
                    let search_config = SearchConfig {
                        search_text: "world",
                        fixed_strings: true,
                        match_whole_word: false,
                        match_case: true,
                        replacement_text: "earth",
                        advanced_regex: false,
                        multiline: false,
                        interpret_escape_sequences: false,
                    };
                    let parsed = test_helpers::must_parse_search_config(search_config);

                    assert_eq!(
                        replace_all_if_match("hello WORLD", &parsed.search, &parsed.replace),
                        None
                    );
                }

                #[test]
                fn test_substring_matches() {
                    let search_config = SearchConfig {
                        search_text: "world",
                        fixed_strings: true,
                        match_whole_word: false,
                        match_case: true,
                        replacement_text: "earth",
                        advanced_regex: false,
                        multiline: false,
                        interpret_escape_sequences: false,
                    };
                    let parsed = test_helpers::must_parse_search_config(search_config);

                    assert_eq!(
                        replace_all_if_match("worldwide", &parsed.search, &parsed.replace),
                        Some("earthwide".to_string())
                    );
                }
            }

            mod whole_word_false_match_case_false {
                use super::*;

                #[test]
                fn test_basic_replacement() {
                    let search_config = SearchConfig {
                        search_text: "world",
                        fixed_strings: true,
                        match_whole_word: false,
                        match_case: false,
                        replacement_text: "earth",
                        advanced_regex: false,
                        multiline: false,
                        interpret_escape_sequences: false,
                    };
                    let parsed = test_helpers::must_parse_search_config(search_config);

                    assert_eq!(
                        replace_all_if_match("hello world", &parsed.search, &parsed.replace),
                        Some("hello earth".to_string())
                    );
                }

                #[test]
                fn test_case_insensitivity() {
                    let search_config = SearchConfig {
                        search_text: "world",
                        fixed_strings: true,
                        match_whole_word: false,
                        match_case: false,
                        replacement_text: "earth",
                        advanced_regex: false,
                        multiline: false,
                        interpret_escape_sequences: false,
                    };
                    let parsed = test_helpers::must_parse_search_config(search_config);

                    assert_eq!(
                        replace_all_if_match("hello WORLD", &parsed.search, &parsed.replace),
                        Some("hello earth".to_string())
                    );
                }

                #[test]
                fn test_substring_matches() {
                    let search_config = SearchConfig {
                        search_text: "world",
                        fixed_strings: true,
                        match_whole_word: false,
                        match_case: false,
                        replacement_text: "earth",
                        advanced_regex: false,
                        multiline: false,
                        interpret_escape_sequences: false,
                    };
                    let parsed = test_helpers::must_parse_search_config(search_config);

                    assert_eq!(
                        replace_all_if_match("WORLDWIDE", &parsed.search, &parsed.replace),
                        Some("earthWIDE".to_string())
                    );
                }
            }
        }

        mod regex_pattern_tests {
            use super::*;

            mod whole_word_true_match_case_true {
                use crate::validation::SearchConfig;

                use super::*;

                #[test]
                fn test_basic_regex() {
                    let re_str = r"w\w+d";
                    let search_config = SearchConfig {
                        search_text: re_str,
                        fixed_strings: false,
                        match_whole_word: true,
                        match_case: true,
                        replacement_text: "earth",
                        advanced_regex: false,
                        multiline: false,
                        interpret_escape_sequences: false,
                    };
                    let parsed = test_helpers::must_parse_search_config(search_config);

                    assert_eq!(
                        replace_all_if_match("hello world", &parsed.search, &parsed.replace),
                        Some("hello earth".to_string())
                    );
                }

                #[test]
                fn test_case_sensitivity() {
                    let re_str = r"world";
                    let search_config = SearchConfig {
                        search_text: re_str,
                        fixed_strings: false,
                        match_whole_word: true,
                        match_case: true,
                        replacement_text: "earth",
                        advanced_regex: false,
                        multiline: false,
                        interpret_escape_sequences: false,
                    };
                    let parsed = test_helpers::must_parse_search_config(search_config);

                    assert_eq!(
                        replace_all_if_match("hello WORLD", &parsed.search, &parsed.replace),
                        None
                    );
                }

                #[test]
                fn test_word_boundaries() {
                    let re_str = r"world";
                    let search_config = SearchConfig {
                        search_text: re_str,
                        fixed_strings: false,
                        match_whole_word: true,
                        match_case: true,
                        replacement_text: "earth",
                        advanced_regex: false,
                        multiline: false,
                        interpret_escape_sequences: false,
                    };
                    let parsed = test_helpers::must_parse_search_config(search_config);

                    assert_eq!(
                        replace_all_if_match("worldwide", &parsed.search, &parsed.replace),
                        None
                    );
                }
            }

            mod whole_word_true_match_case_false {
                use super::*;

                #[test]
                fn test_basic_regex() {
                    let re_str = r"w\w+d";
                    let search_config = SearchConfig {
                        search_text: re_str,
                        fixed_strings: false,
                        match_whole_word: true,
                        match_case: false,
                        replacement_text: "earth",
                        advanced_regex: false,
                        multiline: false,
                        interpret_escape_sequences: false,
                    };
                    let parsed = test_helpers::must_parse_search_config(search_config);

                    assert_eq!(
                        replace_all_if_match("hello WORLD", &parsed.search, &parsed.replace),
                        Some("hello earth".to_string())
                    );
                }

                #[test]
                fn test_word_boundaries() {
                    let re_str = r"world";
                    let search_config = SearchConfig {
                        search_text: re_str,
                        fixed_strings: false,
                        match_whole_word: true,
                        match_case: false,
                        replacement_text: "earth",
                        advanced_regex: false,
                        multiline: false,
                        interpret_escape_sequences: false,
                    };
                    let parsed = test_helpers::must_parse_search_config(search_config);

                    assert_eq!(
                        replace_all_if_match("worldwide", &parsed.search, &parsed.replace),
                        None
                    );
                }

                #[test]
                fn test_special_characters() {
                    let re_str = r"\d+";
                    let search_config = SearchConfig {
                        search_text: re_str,
                        fixed_strings: false,
                        match_whole_word: true,
                        match_case: false,
                        replacement_text: "NUM",
                        advanced_regex: false,
                        multiline: false,
                        interpret_escape_sequences: false,
                    };
                    let parsed = test_helpers::must_parse_search_config(search_config);

                    assert_eq!(
                        replace_all_if_match("test 123 number", &parsed.search, &parsed.replace),
                        Some("test NUM number".to_string())
                    );
                }

                #[test]
                fn test_unicode_word_boundaries() {
                    let re_str = r"\b\p{Script=Han}{2}\b";
                    let search_config = SearchConfig {
                        search_text: re_str,
                        fixed_strings: false,
                        match_whole_word: true,
                        match_case: false,
                        replacement_text: "XX",
                        advanced_regex: false,
                        multiline: false,
                        interpret_escape_sequences: false,
                    };
                    let parsed = test_helpers::must_parse_search_config(search_config);

                    assert!(
                        replace_all_if_match("Text 世界 more", &parsed.search, &parsed.replace)
                            .is_some()
                    );
                    assert!(replace_all_if_match("Text世界more", &parsed.search, "XX").is_none());
                }
            }

            mod whole_word_false_match_case_true {
                use super::*;

                #[test]
                fn test_basic_regex() {
                    let re_str = r"w\w+d";
                    let search_config = SearchConfig {
                        search_text: re_str,
                        fixed_strings: false,
                        match_whole_word: false,
                        match_case: true,
                        replacement_text: "earth",
                        advanced_regex: false,
                        multiline: false,
                        interpret_escape_sequences: false,
                    };
                    let parsed = test_helpers::must_parse_search_config(search_config);

                    assert_eq!(
                        replace_all_if_match("hello world", &parsed.search, &parsed.replace),
                        Some("hello earth".to_string())
                    );
                }

                #[test]
                fn test_case_sensitivity() {
                    let re_str = r"world";
                    let search_config = SearchConfig {
                        search_text: re_str,
                        fixed_strings: false,
                        match_whole_word: false,
                        match_case: true,
                        replacement_text: "earth",
                        advanced_regex: false,
                        multiline: false,
                        interpret_escape_sequences: false,
                    };
                    let parsed = test_helpers::must_parse_search_config(search_config);

                    assert_eq!(
                        replace_all_if_match("hello WORLD", &parsed.search, &parsed.replace),
                        None
                    );
                }

                #[test]
                fn test_substring_matches() {
                    let re_str = r"world";
                    let search_config = SearchConfig {
                        search_text: re_str,
                        fixed_strings: false,
                        match_whole_word: false,
                        match_case: true,
                        replacement_text: "earth",
                        advanced_regex: false,
                        multiline: false,
                        interpret_escape_sequences: false,
                    };
                    let parsed = test_helpers::must_parse_search_config(search_config);

                    assert_eq!(
                        replace_all_if_match("worldwide", &parsed.search, &parsed.replace),
                        Some("earthwide".to_string())
                    );
                }
            }

            mod whole_word_false_match_case_false {
                use super::*;

                #[test]
                fn test_basic_regex() {
                    let re_str = r"w\w+d";
                    let search_config = SearchConfig {
                        search_text: re_str,
                        fixed_strings: false,
                        match_whole_word: false,
                        match_case: false,
                        replacement_text: "earth",
                        advanced_regex: false,
                        multiline: false,
                        interpret_escape_sequences: false,
                    };
                    let parsed = test_helpers::must_parse_search_config(search_config);

                    assert_eq!(
                        replace_all_if_match("hello WORLD", &parsed.search, &parsed.replace),
                        Some("hello earth".to_string())
                    );
                }

                #[test]
                fn test_substring_matches() {
                    let re_str = r"world";
                    let search_config = SearchConfig {
                        search_text: re_str,
                        fixed_strings: false,
                        match_whole_word: false,
                        match_case: false,
                        replacement_text: "earth",
                        advanced_regex: false,
                        multiline: false,
                        interpret_escape_sequences: false,
                    };
                    let parsed = test_helpers::must_parse_search_config(search_config);

                    assert_eq!(
                        replace_all_if_match("WORLDWIDE", &parsed.search, &parsed.replace),
                        Some("earthWIDE".to_string())
                    );
                }

                #[test]
                fn test_complex_pattern() {
                    let re_str = r"\d{3}-\d{2}-\d{4}";
                    let search_config = SearchConfig {
                        search_text: re_str,
                        fixed_strings: false,
                        match_whole_word: false,
                        match_case: false,
                        replacement_text: "XXX-XX-XXXX",
                        advanced_regex: false,
                        multiline: false,
                        interpret_escape_sequences: false,
                    };
                    let parsed = test_helpers::must_parse_search_config(search_config);

                    assert_eq!(
                        replace_all_if_match("SSN: 123-45-6789", &parsed.search, &parsed.replace),
                        Some("SSN: XXX-XX-XXXX".to_string())
                    );
                }
            }
        }

        mod fancy_regex_pattern_tests {
            use super::*;

            mod whole_word_true_match_case_true {

                use super::*;

                #[test]
                fn test_lookbehind() {
                    let re_str = r"(?<=@)\w+";
                    let search_config = SearchConfig {
                        search_text: re_str,
                        match_whole_word: true,
                        fixed_strings: false,
                        advanced_regex: true,
                        multiline: false,
                        match_case: true,
                        replacement_text: "domain",
                        interpret_escape_sequences: false,
                    };
                    let parsed = test_helpers::must_parse_search_config(search_config);

                    assert_eq!(
                        replace_all_if_match(
                            "email: user@example.com",
                            &parsed.search,
                            &parsed.replace
                        ),
                        Some("email: user@domain.com".to_string())
                    );
                }

                #[test]
                fn test_lookahead() {
                    let re_str = r"\w+(?=\.\w+$)";
                    let search_config = SearchConfig {
                        search_text: re_str,
                        match_whole_word: true,
                        fixed_strings: false,
                        advanced_regex: true,
                        multiline: false,
                        match_case: true,
                        replacement_text: "report",
                        interpret_escape_sequences: false,
                    };
                    let parsed = test_helpers::must_parse_search_config(search_config);

                    assert_eq!(
                        replace_all_if_match("file: document.pdf", &parsed.search, &parsed.replace),
                        Some("file: report.pdf".to_string())
                    );
                }

                #[test]
                fn test_case_sensitivity() {
                    let re_str = r"world";
                    let search_config = SearchConfig {
                        search_text: re_str,
                        match_whole_word: true,
                        fixed_strings: false,
                        advanced_regex: true,
                        multiline: false,
                        match_case: true,
                        replacement_text: "earth",
                        interpret_escape_sequences: false,
                    };
                    let parsed = test_helpers::must_parse_search_config(search_config);

                    assert_eq!(
                        replace_all_if_match("hello WORLD", &parsed.search, &parsed.replace),
                        None
                    );
                }
            }

            mod whole_word_true_match_case_false {
                use super::*;

                #[test]
                fn test_lookbehind_case_insensitive() {
                    let re_str = r"(?<=@)\w+";
                    let search_config = SearchConfig {
                        search_text: re_str,
                        match_whole_word: true,
                        fixed_strings: false,
                        advanced_regex: true,
                        multiline: false,
                        match_case: false,
                        replacement_text: "domain",
                        interpret_escape_sequences: false,
                    };
                    let parsed = test_helpers::must_parse_search_config(search_config);

                    assert_eq!(
                        replace_all_if_match(
                            "email: user@EXAMPLE.com",
                            &parsed.search,
                            &parsed.replace
                        ),
                        Some("email: user@domain.com".to_string())
                    );
                }

                #[test]
                fn test_word_boundaries() {
                    let re_str = r"world";
                    let search_config = SearchConfig {
                        search_text: re_str,
                        match_whole_word: true,
                        fixed_strings: false,
                        advanced_regex: true,
                        multiline: false,
                        match_case: false,
                        replacement_text: "earth",
                        interpret_escape_sequences: false,
                    };
                    let parsed = test_helpers::must_parse_search_config(search_config);

                    assert_eq!(
                        replace_all_if_match("worldwide", &parsed.search, &parsed.replace),
                        None
                    );
                }
            }

            mod whole_word_false_match_case_true {
                use super::*;

                #[test]
                fn test_complex_pattern() {
                    let re_str = r"(?<=\d{4}-\d{2}-\d{2}T)\d{2}:\d{2}";
                    let search_config = SearchConfig {
                        search_text: re_str,
                        match_whole_word: false,
                        fixed_strings: false,
                        advanced_regex: true,
                        multiline: false,
                        match_case: true,
                        replacement_text: "XX:XX",
                        interpret_escape_sequences: false,
                    };
                    let parsed = test_helpers::must_parse_search_config(search_config);

                    assert_eq!(
                        replace_all_if_match(
                            "Timestamp: 2023-01-15T14:30:00Z",
                            &parsed.search,
                            &parsed.replace
                        ),
                        Some("Timestamp: 2023-01-15TXX:XX:00Z".to_string())
                    );
                }

                #[test]
                fn test_case_sensitivity() {
                    let re_str = r"WORLD";
                    let search_config = SearchConfig {
                        search_text: re_str,
                        match_whole_word: false,
                        fixed_strings: false,
                        advanced_regex: true,
                        multiline: false,
                        match_case: true,
                        replacement_text: "earth",
                        interpret_escape_sequences: false,
                    };
                    let parsed = test_helpers::must_parse_search_config(search_config);

                    assert_eq!(
                        replace_all_if_match("hello world", &parsed.search, &parsed.replace),
                        None
                    );
                }
            }

            mod whole_word_false_match_case_false {
                use super::*;

                #[test]
                fn test_complex_pattern_case_insensitive() {
                    let re_str = r"(?<=\[)\w+(?=\])";
                    let search_config = SearchConfig {
                        search_text: re_str,
                        match_whole_word: false,
                        fixed_strings: false,
                        advanced_regex: true,
                        multiline: false,
                        match_case: false,
                        replacement_text: "ERROR",
                        interpret_escape_sequences: false,
                    };
                    let parsed = test_helpers::must_parse_search_config(search_config);

                    assert_eq!(
                        replace_all_if_match(
                            "Tag: [WARNING] message",
                            &parsed.search,
                            &parsed.replace
                        ),
                        Some("Tag: [ERROR] message".to_string())
                    );
                }

                #[test]
                fn test_unicode_support() {
                    let re_str = r"\p{Greek}+";
                    let search_config = SearchConfig {
                        search_text: re_str,
                        match_whole_word: false,
                        fixed_strings: false,
                        advanced_regex: true,
                        multiline: false,
                        match_case: false,
                        replacement_text: "GREEK",
                        interpret_escape_sequences: false,
                    };
                    let parsed = test_helpers::must_parse_search_config(search_config);

                    assert_eq!(
                        replace_all_if_match("Symbol: αβγδ", &parsed.search, &parsed.replace),
                        Some("Symbol: GREEK".to_string())
                    );
                }
            }
        }

        #[test]
        fn test_multiple_replacements() {
            let search_config = SearchConfig {
                search_text: "world",
                fixed_strings: true,
                match_whole_word: true,
                match_case: false,
                replacement_text: "earth",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("world hello world", &parsed.search, &parsed.replace),
                Some("earth hello earth".to_string())
            );
        }

        #[test]
        fn test_no_match() {
            let search_config = SearchConfig {
                search_text: "world",
                fixed_strings: true,
                match_whole_word: true,
                match_case: false,
                replacement_text: "earth",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("worldwide", &parsed.search, &parsed.replace),
                None
            );
            let search_config = SearchConfig {
                search_text: "world",
                fixed_strings: true,
                match_whole_word: true,
                match_case: false,
                replacement_text: "earth",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("_world_", &parsed.search, &parsed.replace),
                None
            );
        }

        #[test]
        fn test_word_boundaries() {
            let search_config = SearchConfig {
                search_text: "world",
                fixed_strings: true,
                match_whole_word: true,
                match_case: false,
                replacement_text: "earth",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match(",world-", &parsed.search, &parsed.replace),
                Some(",earth-".to_string())
            );
            let search_config = SearchConfig {
                search_text: "world",
                fixed_strings: true,
                match_whole_word: true,
                match_case: false,
                replacement_text: "earth",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("world-word", &parsed.search, &parsed.replace),
                Some("earth-word".to_string())
            );
            let search_config = SearchConfig {
                search_text: "world",
                fixed_strings: true,
                match_whole_word: true,
                match_case: false,
                replacement_text: "earth",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("Hello-world!", &parsed.search, &parsed.replace),
                Some("Hello-earth!".to_string())
            );
        }

        #[test]
        fn test_case_sensitive() {
            let search_config = SearchConfig {
                search_text: "world",
                fixed_strings: true,
                match_whole_word: true,
                match_case: true,
                replacement_text: "earth",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("Hello WORLD", &parsed.search, &parsed.replace),
                None
            );
            let search_config = SearchConfig {
                search_text: "wOrld",
                fixed_strings: true,
                match_whole_word: true,
                match_case: true,
                replacement_text: "earth",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("Hello world", &parsed.search, &parsed.replace),
                None
            );
        }

        #[test]
        fn test_empty_strings() {
            let search_config = SearchConfig {
                search_text: "world",
                fixed_strings: true,
                match_whole_word: true,
                match_case: false,
                replacement_text: "earth",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("", &parsed.search, &parsed.replace),
                None
            );
            let search_config = SearchConfig {
                search_text: "",
                fixed_strings: true,
                match_whole_word: true,
                match_case: false,
                replacement_text: "earth",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("hello world", &parsed.search, &parsed.replace),
                None
            );
        }

        #[test]
        fn test_substring_no_match() {
            let search_config = SearchConfig {
                search_text: "world",
                fixed_strings: true,
                match_whole_word: true,
                match_case: false,
                replacement_text: "earth",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("worldwide web", &parsed.search, &parsed.replace),
                None
            );
            let search_config = SearchConfig {
                search_text: "world",
                fixed_strings: true,
                match_whole_word: true,
                match_case: false,
                replacement_text: "earth",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("underworld", &parsed.search, &parsed.replace),
                None
            );
        }

        #[test]
        fn test_special_regex_chars() {
            let search_config = SearchConfig {
                search_text: "(world)",
                fixed_strings: true,
                match_whole_word: true,
                match_case: false,
                replacement_text: "earth",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("hello (world)", &parsed.search, &parsed.replace),
                Some("hello earth".to_string())
            );
            let search_config = SearchConfig {
                search_text: "world.*",
                fixed_strings: true,
                match_whole_word: true,
                match_case: false,
                replacement_text: "ea+rth",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("hello world.*", &parsed.search, &parsed.replace),
                Some("hello ea+rth".to_string())
            );
        }

        #[test]
        fn test_basic_regex_patterns() {
            let re_str = r"ax*b";
            let search_config = SearchConfig {
                search_text: re_str,
                fixed_strings: false,
                match_whole_word: true,
                match_case: false,
                replacement_text: "NEW",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("foo axxxxb bar", &parsed.search, &parsed.replace),
                Some("foo NEW bar".to_string())
            );
            let search_config = SearchConfig {
                search_text: re_str,
                fixed_strings: false,
                match_whole_word: true,
                match_case: false,
                replacement_text: "NEW",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("fooaxxxxb bar", &parsed.search, &parsed.replace),
                None
            );
        }

        #[test]
        fn test_patterns_with_spaces() {
            let re_str = r"hel+o world";
            let search_config = SearchConfig {
                search_text: re_str,
                fixed_strings: false,
                match_whole_word: true,
                match_case: false,
                replacement_text: "hi earth",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("say hello world!", &parsed.search, &parsed.replace),
                Some("say hi earth!".to_string())
            );
            let search_config = SearchConfig {
                search_text: re_str,
                fixed_strings: false,
                match_whole_word: true,
                match_case: false,
                replacement_text: "hi earth",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("helloworld", &parsed.search, &parsed.replace),
                None
            );
        }

        #[test]
        fn test_multiple_matches() {
            let re_str = r"a+b+";
            let search_config = SearchConfig {
                search_text: re_str,
                fixed_strings: false,
                match_whole_word: true,
                match_case: false,
                replacement_text: "X",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("foo aab abb", &parsed.search, &parsed.replace),
                Some("foo X X".to_string())
            );
            let search_config = SearchConfig {
                search_text: re_str,
                fixed_strings: false,
                match_whole_word: true,
                match_case: false,
                replacement_text: "X",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("ab abaab abb", &parsed.search, &parsed.replace),
                Some("X abaab X".to_string())
            );
            let search_config = SearchConfig {
                search_text: re_str,
                fixed_strings: false,
                match_whole_word: true,
                match_case: false,
                replacement_text: "X",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("ababaababb", &parsed.search, &parsed.replace),
                None
            );
            let search_config = SearchConfig {
                search_text: re_str,
                fixed_strings: false,
                match_whole_word: true,
                match_case: false,
                replacement_text: "X",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("ab ab aab abb", &parsed.search, &parsed.replace),
                Some("X X X X".to_string())
            );
        }

        #[test]
        fn test_boundary_cases() {
            let re_str = r"foo\s*bar";
            // At start of string
            let search_config = SearchConfig {
                search_text: re_str,
                fixed_strings: false,
                match_whole_word: true,
                match_case: false,
                replacement_text: "TEST",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("foo bar baz", &parsed.search, &parsed.replace),
                Some("TEST baz".to_string())
            );
            // At end of string
            let search_config = SearchConfig {
                search_text: re_str,
                fixed_strings: false,
                match_whole_word: true,
                match_case: false,
                replacement_text: "TEST",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("baz foo bar", &parsed.search, &parsed.replace),
                Some("baz TEST".to_string())
            );
            // With punctuation
            let search_config = SearchConfig {
                search_text: re_str,
                fixed_strings: false,
                match_whole_word: true,
                match_case: false,
                replacement_text: "TEST",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("a (?( foo  bar)", &parsed.search, &parsed.replace),
                Some("a (?( TEST)".to_string())
            );
        }

        #[test]
        fn test_with_punctuation() {
            let re_str = r"a\d+b";
            let search_config = SearchConfig {
                search_text: re_str,
                fixed_strings: false,
                match_whole_word: true,
                match_case: false,
                replacement_text: "X",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("(a42b)", &parsed.search, &parsed.replace),
                Some("(X)".to_string())
            );
            let search_config = SearchConfig {
                search_text: re_str,
                fixed_strings: false,
                match_whole_word: true,
                match_case: false,
                replacement_text: "X",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("foo.a123b!bar", &parsed.search, &parsed.replace),
                Some("foo.X!bar".to_string())
            );
        }

        #[test]
        fn test_complex_patterns() {
            let re_str = r"[a-z]+\d+[a-z]+";
            let search_config = SearchConfig {
                search_text: re_str,
                fixed_strings: false,
                match_whole_word: true,
                match_case: false,
                replacement_text: "NEW",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("test9 abc123def 8xyz", &parsed.search, &parsed.replace),
                Some("test9 NEW 8xyz".to_string())
            );
            let search_config = SearchConfig {
                search_text: re_str,
                fixed_strings: false,
                match_whole_word: true,
                match_case: false,
                replacement_text: "NEW",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("test9abc123def8xyz", &parsed.search, &parsed.replace),
                None
            );
        }

        #[test]
        fn test_optional_patterns() {
            let re_str = r"colou?r";
            let search_config = SearchConfig {
                search_text: re_str,
                fixed_strings: false,
                match_whole_word: true,
                match_case: false,
                replacement_text: "X",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("my color and colour", &parsed.search, &parsed.replace),
                Some("my X and X".to_string())
            );
        }

        #[test]
        fn test_empty_haystack() {
            let re_str = r"test";
            let search_config = SearchConfig {
                search_text: re_str,
                fixed_strings: false,
                match_whole_word: true,
                match_case: false,
                replacement_text: "NEW",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("", &parsed.search, &parsed.replace),
                None
            );
        }

        #[test]
        fn test_empty_search_regex() {
            let re_str = r"";
            let search_config = SearchConfig {
                search_text: re_str,
                fixed_strings: false,
                match_whole_word: true,
                match_case: false,
                replacement_text: "NEW",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("search", &parsed.search, &parsed.replace),
                None
            );
        }

        #[test]
        fn test_single_char() {
            let re_str = r"a";
            let search_config = SearchConfig {
                search_text: re_str,
                fixed_strings: false,
                match_whole_word: true,
                match_case: false,
                replacement_text: "X",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("b a c", &parsed.search, &parsed.replace),
                Some("b X c".to_string())
            );
            let search_config = SearchConfig {
                search_text: re_str,
                fixed_strings: false,
                match_whole_word: true,
                match_case: false,
                replacement_text: "X",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("bac", &parsed.search, &parsed.replace),
                None
            );
        }

        #[test]
        fn test_escaped_chars() {
            let re_str = r"\(\d+\)";
            let search_config = SearchConfig {
                search_text: re_str,
                fixed_strings: false,
                match_whole_word: true,
                match_case: false,
                replacement_text: "X",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("test (123) foo", &parsed.search, &parsed.replace),
                Some("test X foo".to_string())
            );
        }

        #[test]
        fn test_with_unicode() {
            let re_str = r"λ\d+";
            let search_config = SearchConfig {
                search_text: re_str,
                fixed_strings: false,
                match_whole_word: true,
                match_case: false,
                replacement_text: "X",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("calc λ123 β", &parsed.search, &parsed.replace),
                Some("calc X β".to_string())
            );
            let search_config = SearchConfig {
                search_text: re_str,
                fixed_strings: false,
                match_whole_word: true,
                match_case: false,
                replacement_text: "X",
                advanced_regex: false,
                multiline: false,
                interpret_escape_sequences: false,
            };
            let parsed = test_helpers::must_parse_search_config(search_config);
            assert_eq!(
                replace_all_if_match("calcλ123", &parsed.search, &parsed.replace),
                None
            );
        }
    }

    #[cfg(unix)]
    mod permission_preservation_tests {
        use std::os::unix::fs::PermissionsExt;

        use super::*;

        const MODE_PERMISSIONS_MASK: u32 = 0o777;

        fn assert_permissions_preserved(file_path: &Path, expected_mode: u32) {
            let final_perms = std::fs::metadata(file_path).unwrap().permissions();
            assert_eq!(final_perms.mode() & MODE_PERMISSIONS_MASK, expected_mode);
        }

        #[test]
        fn test_replace_in_file_preserves_permissions() {
            let temp_dir = TempDir::new().unwrap();
            let file_path = create_test_file(&temp_dir, "test.txt", "old text\n");
            std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o644)).unwrap();

            let mut results = vec![create_search_result_with_replacement(
                file_path.to_str().unwrap(),
                1,
                "old text",
                LineEnding::Lf,
                "new text",
                true,
                None,
            )];

            replace_in_file(&mut results).unwrap();
            assert_permissions_preserved(&file_path, 0o644);
        }

        #[test]
        fn test_replace_in_memory_preserves_permissions() {
            let temp_dir = TempDir::new().unwrap();
            let file_path = create_test_file(&temp_dir, "test.txt", "old text\n");
            std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o755)).unwrap();

            let result = replace_in_memory(&file_path, &fixed_search("old"), "new").unwrap();
            assert!(result);
            assert_permissions_preserved(&file_path, 0o755);
        }

        #[test]
        fn test_replace_preserves_restrictive_permissions() {
            let temp_dir = TempDir::new().unwrap();
            let file_path = create_test_file(&temp_dir, "test.txt", "old text\n");
            std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o600)).unwrap();

            let mut results = vec![create_search_result_with_replacement(
                file_path.to_str().unwrap(),
                1,
                "old text",
                LineEnding::Lf,
                "new text",
                true,
                None,
            )];

            replace_in_file(&mut results).unwrap();
            assert_permissions_preserved(&file_path, 0o600);
        }

        #[test]
        fn test_replace_preserves_permissive_permissions() {
            let temp_dir = TempDir::new().unwrap();
            let file_path = create_test_file(&temp_dir, "test.txt", "old text\n");
            std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o777)).unwrap();

            let mut results = vec![create_search_result_with_replacement(
                file_path.to_str().unwrap(),
                1,
                "old text",
                LineEnding::Lf,
                "new text",
                true,
                None,
            )];

            replace_in_file(&mut results).unwrap();
            assert_permissions_preserved(&file_path, 0o777);
        }
    }

    mod multiline_replace_tests {
        use super::*;
        use crate::search::{ByteRangeParams, Line, search_multiline};

        /// Helper to create a single-line `ByteRange` result for testing.
        /// `line_content` is the full line content (without newline).
        /// `match_start` and `match_end` are byte positions within the line content.
        /// `byte_start` is the absolute byte offset in the file.
        fn create_single_line_byte_range_result(
            path: &Path,
            line_number: usize,
            line_content: &str,
            match_start: usize,
            match_end: usize,
            byte_start: usize,
            replacement: &str,
        ) -> SearchResultWithReplacement {
            let expected_content = line_content[match_start..match_end].to_string();
            let byte_end = byte_start + expected_content.len();

            SearchResultWithReplacement {
                search_result: SearchResult::new_byte_range(ByteRangeParams {
                    path: Some(path.to_path_buf()),
                    lines: vec![(
                        line_number,
                        Line {
                            content: line_content.to_string(),
                            line_ending: LineEnding::Lf,
                        },
                    )],
                    match_start_in_first_line: match_start,
                    match_end_in_last_line: match_end,
                    byte_start,
                    byte_end,
                    content: expected_content,
                    included: true,
                }),
                replacement: replacement.to_string(),
                replace_result: None,
                preview_error: None,
            }
        }

        /// Helper to create a `ByteRange` `SearchResult` for testing multiline replacement.
        /// `byte_start` and `byte_end` define the byte range to replace (exclusive end).
        /// Lines are constructed from the `content`.
        fn create_byte_range_result(
            path: &str,
            start_line: usize,
            end_line: usize,
            byte_start: usize,
            byte_end: usize,
            content: &str,
            replacement: &str,
        ) -> SearchResultWithReplacement {
            // Parse `content` into lines
            let mut lines: Vec<(usize, Line)> = Vec::new();
            let mut line_num = start_line;
            let mut remaining = content;

            while !remaining.is_empty() {
                let (content, line_ending, rest) = if let Some(crlf_pos) = remaining.find("\r\n") {
                    let lf_pos = remaining.find('\n');
                    // Check if \n comes before \r\n (meaning standalone \n)
                    if let Some(pos) = lf_pos
                        && pos < crlf_pos
                    {
                        (&remaining[..pos], LineEnding::Lf, &remaining[pos + 1..])
                    } else {
                        (
                            &remaining[..crlf_pos],
                            LineEnding::CrLf,
                            &remaining[crlf_pos + 2..],
                        )
                    }
                } else if let Some(pos) = remaining.find('\n') {
                    (&remaining[..pos], LineEnding::Lf, &remaining[pos + 1..])
                } else {
                    // No newline - this is the last partial line
                    (remaining, LineEnding::None, "")
                };

                lines.push((
                    line_num,
                    Line {
                        content: content.to_string(),
                        line_ending,
                    },
                ));
                line_num += 1;
                remaining = rest;
            }

            // Validate that the computed line count matches the expected end_line
            let computed_end_line = start_line + lines.len() - 1;
            assert_eq!(
                computed_end_line,
                end_line,
                "Line count mismatch: content has {} lines (ending at line {}), but end_line was {}",
                lines.len(),
                computed_end_line,
                end_line
            );

            // For multiline matches, we assume match starts at beginning of first line (0)
            // and ends at the end of the last line's content (excluding line ending)
            let match_start_in_first_line = 0;
            let match_end_in_last_line = if let Some(last_line) = lines.last() {
                last_line.1.content.len()
            } else {
                0
            };

            SearchResultWithReplacement {
                search_result: SearchResult::new_byte_range(ByteRangeParams {
                    path: Some(PathBuf::from(path)),
                    lines,
                    match_start_in_first_line,
                    match_end_in_last_line,
                    byte_start,
                    byte_end,
                    content: content.to_string(),
                    included: true,
                }),
                replacement: replacement.to_string(),
                replace_result: None,
                preview_error: None,
            }
        }

        /// Helper to create a `ByteRange` `SearchResult` from line content.
        /// Computes byte offsets by reading the file and finding the line positions.
        fn create_search_result_with_replacement(
            path: &str,
            start_line: usize,
            lines_content: &[(&str, LineEnding)],
            replacement: &str,
        ) -> SearchResultWithReplacement {
            use std::io::{BufRead, BufReader};

            let file = std::fs::File::open(path).expect("Failed to open test file");
            let reader = BufReader::new(file);

            let mut byte_start = 0;

            // Skip to start_line and track byte position
            for line_result in reader.lines().take(start_line.saturating_sub(1)) {
                let line = line_result.expect("Failed to read line");
                byte_start += line.len() + 1; // +1 for newline
            }

            // Build expected content from lines
            let content = lines_content
                .iter()
                .fold(String::new(), |mut acc, (content, ending)| {
                    use std::fmt::Write;
                    write!(acc, "{}{}", content, ending.as_str()).unwrap();
                    acc
                });

            let byte_end = byte_start + content.len();
            let end_line = start_line + lines_content.len() - 1;

            create_byte_range_result(
                path,
                start_line,
                end_line,
                byte_start,
                byte_end,
                &content,
                replacement,
            )
        }

        #[test]
        fn test_single_multiline_replacement() {
            let temp_dir = TempDir::new().unwrap();
            // "line 1\nline 2\nline 3\nline 4\nline 5\n"
            // bytes: 0-6=line1, 7-13=line2, 14-20=line3, 21-27=line4, 28-34=line5
            let file_path = create_test_file(
                &temp_dir,
                "test.txt",
                "line 1\nline 2\nline 3\nline 4\nline 5\n",
            );

            // Replace lines 2-4: "line 2\nline 3\nline 4\n" = bytes 7-28 (exclusive end)
            let mut results = vec![create_byte_range_result(
                file_path.to_str().unwrap(),
                2,
                4,
                7,
                28,
                "line 2\nline 3\nline 4\n",
                "REPLACED\n",
            )];

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());
            assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));

            assert_file_content(&file_path, "line 1\nREPLACED\nline 5\n");
        }

        #[test]
        fn test_non_overlapping_multiline_replacements() {
            let temp_dir = TempDir::new().unwrap();
            // "line 1\nline 2\nline 3\nline 4\nline 5\nline 6\nline 7\n"
            // bytes: 0-6=line1, 7-13=line2, 14-20=line3, 21-27=line4, 28-34=line5, 35-41=line6, 42-48=line7
            let file_path = create_test_file(
                &temp_dir,
                "test.txt",
                "line 1\nline 2\nline 3\nline 4\nline 5\nline 6\nline 7\n",
            );

            let mut results = vec![
                // Replace lines 1-2: "line 1\nline 2\n" = bytes 0-14 (exclusive end)
                create_byte_range_result(
                    file_path.to_str().unwrap(),
                    1,
                    2,
                    0,
                    14,
                    "line 1\nline 2\n",
                    "FIRST\n",
                ),
                // Replace lines 5-7: "line 5\nline 6\nline 7\n" = bytes 28-49 (exclusive end)
                create_byte_range_result(
                    file_path.to_str().unwrap(),
                    5,
                    7,
                    28,
                    49,
                    "line 5\nline 6\nline 7\n",
                    "SECOND\n",
                ),
            ];

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());
            assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
            assert_eq!(results[1].replace_result, Some(ReplaceResult::Success));

            assert_file_content(&file_path, "FIRST\nline 3\nline 4\nSECOND\n");
        }

        #[test]
        fn test_conflict_overlapping_ranges() {
            let temp_dir = TempDir::new().unwrap();
            // "line 1\nline 2\nline 3\nline 4\nline 5\n"
            // bytes: 0-6=line1, 7-13=line2, 14-20=line3, 21-27=line4, 28-34=line5
            let file_path = create_test_file(
                &temp_dir,
                "test.txt",
                "line 1\nline 2\nline 3\nline 4\nline 5\n",
            );

            // First replacement: lines 2-4 = bytes 7-28 (exclusive end)
            // Second replacement: lines 3-5 = bytes 14-35 (exclusive end, overlaps with first)
            let mut results = vec![
                create_byte_range_result(
                    file_path.to_str().unwrap(),
                    2,
                    4,
                    7,
                    28,
                    "line 2\nline 3\nline 4\n",
                    "FIRST\n",
                ),
                create_byte_range_result(
                    file_path.to_str().unwrap(),
                    3,
                    5,
                    14,
                    35,
                    "line 3\nline 4\nline 5\n",
                    "SECOND\n",
                ),
            ];

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());

            // First succeeds, second conflicts
            assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
            assert!(matches!(
                results[1].replace_result,
                Some(ReplaceResult::Error(ref msg)) if msg.contains("Conflicts")
            ));

            // Only first replacement applied
            assert_file_content(&file_path, "line 1\nFIRST\nline 5\n");
        }

        #[test]
        fn test_multiple_overlapping_conflicts() {
            let temp_dir = TempDir::new().unwrap();
            // File: "line 1\nline 2\n...line 15\n"
            // Byte positions:
            // lines 1-9: 7 bytes each (bytes 0-62)
            // lines 10-15: 8 bytes each
            // line 9: 56-62, line 10: 63-70, line 11: 71-78, line 12: 79-86, line 13: 87-94
            let file_content = (1..=15)
                .map(|i| format!("line {i}"))
                .collect::<Vec<_>>()
                .join("\n")
                + "\n";
            let file_path = create_test_file(&temp_dir, "test.txt", &file_content);

            let mut results = vec![
                // First: lines 9-11 = bytes 56-79 (exclusive end)
                create_byte_range_result(
                    file_path.to_str().unwrap(),
                    9,
                    11,
                    56,
                    79,
                    "line 9\nline 10\nline 11\n",
                    "FIRST\n",
                ),
                // Second: lines 10-13 = bytes 63-95 (exclusive end, overlaps with first)
                create_byte_range_result(
                    file_path.to_str().unwrap(),
                    10,
                    13,
                    63,
                    95,
                    "line 10\nline 11\nline 12\nline 13\n",
                    "SECOND\n",
                ),
                // Third: line 12 = bytes 79-87 (exclusive end, no overlap with first after first succeeds)
                create_byte_range_result(
                    file_path.to_str().unwrap(),
                    12,
                    12,
                    79,
                    87,
                    "line 12\n",
                    "THIRD\n",
                ),
            ];

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());

            // First succeeds (9-11)
            assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
            // Second conflicts (10-13 overlaps with 9-11)
            assert!(matches!(
                results[1].replace_result,
                Some(ReplaceResult::Error(ref msg)) if msg.contains("Conflicts")
            ));
            // Third succeeds (12-12, no overlap with first which ends at byte 78)
            assert_eq!(results[2].replace_result, Some(ReplaceResult::Success));

            let expected = "line 1\nline 2\nline 3\nline 4\nline 5\nline 6\nline 7\nline 8\nFIRST\nTHIRD\nline 13\nline 14\nline 15\n";
            assert_file_content(&file_path, expected);
        }

        #[test]
        fn test_conflict_detection_byte_offsets_no_overlap() {
            // Test that non-overlapping byte offsets on same line don't conflict
            let temp_dir = TempDir::new().unwrap();
            let file_path = create_test_file(&temp_dir, "test.txt", "abc def ghi\n");
            let line_content = "abc def ghi";

            let mut results = vec![
                create_single_line_byte_range_result(&file_path, 1, line_content, 0, 3, 0, "XXX"),
                create_single_line_byte_range_result(&file_path, 1, line_content, 4, 7, 4, "YYY"),
                create_single_line_byte_range_result(&file_path, 1, line_content, 8, 11, 8, "ZZZ"),
            ];

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());

            // All three should succeed (no byte overlap)
            assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
            assert_eq!(results[1].replace_result, Some(ReplaceResult::Success));
            assert_eq!(results[2].replace_result, Some(ReplaceResult::Success));

            // Verify file content: all three replaced
            assert_file_content(&file_path, "XXX YYY ZZZ\n");
        }

        #[test]
        fn test_conflict_detection_byte_offsets_with_overlap() {
            // Test that overlapping byte offsets are detected as conflicts
            let temp_dir = TempDir::new().unwrap();
            let file_path = create_test_file(&temp_dir, "test.txt", "abcdef\n");
            let line_content = "abcdef";

            let mut results = vec![
                create_single_line_byte_range_result(&file_path, 1, line_content, 0, 3, 0, "XXX"),
                create_single_line_byte_range_result(&file_path, 1, line_content, 2, 6, 2, "YYY"),
            ];

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());

            // First should succeed
            assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
            // Second should be marked as conflict (overlaps with first at byte 2)
            assert_eq!(
                results[1].replace_result,
                Some(ReplaceResult::Error(
                    "Conflicts with previous replacement".to_owned()
                ))
            );
            // File should only have first replacement
            assert_file_content(&file_path, "XXXdef\n");
        }

        #[test]
        fn test_conflict_detection_byte_offsets_adjacent() {
            // Test that adjacent (touching) byte ranges conflict
            // Since byte offsets are inclusive, "abc" ends at byte 2 and "cdef" starts at byte 2,
            // so they overlap at byte 2 (the 'c')
            let temp_dir = TempDir::new().unwrap();
            let file_path = create_test_file(&temp_dir, "test.txt", "abcdef\n");
            let line_content = "abcdef";

            let mut results = vec![
                create_single_line_byte_range_result(&file_path, 1, line_content, 0, 3, 0, "XXX"),
                create_single_line_byte_range_result(&file_path, 1, line_content, 2, 6, 2, "YYY"),
            ];

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());

            // First should succeed
            assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
            // Second should be marked as conflict (start_byte <= last_end_byte: 2 <= 2)
            assert_eq!(
                results[1].replace_result,
                Some(ReplaceResult::Error(
                    "Conflicts with previous replacement".to_owned()
                ))
            );
            // File should only have first replacement
            assert_file_content(&file_path, "XXXdef\n");
        }

        #[test]
        fn test_conflict_detection_line_level_adjacent() {
            // Test that adjacent lines (no overlap) don't conflict
            let temp_dir = TempDir::new().unwrap();
            let file_path = create_test_file(&temp_dir, "test.txt", "line 1\nline 2\nline 3\n");

            let mut results = vec![
                SearchResultWithReplacement {
                    search_result: SearchResult::new_line(
                        Some(file_path.clone()),
                        1,
                        "line 1".to_string(),
                        LineEnding::Lf,
                        true,
                    ),
                    replacement: "XXX\n".to_string(),
                    replace_result: None,
                    preview_error: None,
                },
                SearchResultWithReplacement {
                    search_result: SearchResult::new_line(
                        Some(file_path),
                        2,
                        "line 2".to_string(),
                        LineEnding::Lf,
                        true,
                    ),
                    replacement: "YYY\n".to_string(),
                    replace_result: None,
                    preview_error: None,
                },
            ];

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());

            // Both should succeed (no overlap: line 2 > line 1)
            assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
            assert_eq!(results[1].replace_result, Some(ReplaceResult::Success));
        }

        #[test]
        fn test_adjacent_non_overlapping() {
            let temp_dir = TempDir::new().unwrap();
            let file_path = create_test_file(
                &temp_dir,
                "test.txt",
                "line 1\nline 2\nline 3\nline 4\nline 5\nline 6\nline 7\n",
            );

            let mut results = vec![
                create_search_result_with_replacement(
                    file_path.to_str().unwrap(),
                    1,
                    &[
                        ("line 1", LineEnding::Lf),
                        ("line 2", LineEnding::Lf),
                        ("line 3", LineEnding::Lf),
                    ],
                    "FIRST\n",
                ),
                create_search_result_with_replacement(
                    file_path.to_str().unwrap(),
                    4,
                    &[
                        ("line 4", LineEnding::Lf),
                        ("line 5", LineEnding::Lf),
                        ("line 6", LineEnding::Lf),
                    ],
                    "SECOND\n",
                ),
            ];

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());
            assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
            assert_eq!(results[1].replace_result, Some(ReplaceResult::Success));

            assert_file_content(&file_path, "FIRST\nSECOND\nline 7\n");
        }

        #[test]
        fn test_partial_overlap() {
            let temp_dir = TempDir::new().unwrap();
            let file_path = create_test_file(
                &temp_dir,
                "test.txt",
                "line 1\nline 2\nline 3\nline 4\nline 5\nline 6\nline 7\nline 8\n",
            );

            let mut results = vec![
                create_search_result_with_replacement(
                    file_path.to_str().unwrap(),
                    1,
                    &[
                        ("line 1", LineEnding::Lf),
                        ("line 2", LineEnding::Lf),
                        ("line 3", LineEnding::Lf),
                        ("line 4", LineEnding::Lf),
                        ("line 5", LineEnding::Lf),
                    ],
                    "FIRST\n",
                ),
                create_search_result_with_replacement(
                    file_path.to_str().unwrap(),
                    3,
                    &[
                        ("line 3", LineEnding::Lf),
                        ("line 4", LineEnding::Lf),
                        ("line 5", LineEnding::Lf),
                        ("line 6", LineEnding::Lf),
                        ("line 7", LineEnding::Lf),
                        ("line 8", LineEnding::Lf),
                    ],
                    "SECOND\n",
                ),
            ];

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());
            assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
            assert!(matches!(
                results[1].replace_result,
                Some(ReplaceResult::Error(ref msg)) if msg.contains("Conflicts")
            ));

            assert_file_content(&file_path, "FIRST\nline 6\nline 7\nline 8\n");
        }

        #[test]
        fn test_single_line_between_multiline() {
            let temp_dir = TempDir::new().unwrap();
            let file_path = create_test_file(
                &temp_dir,
                "test.txt",
                "line 1\nline 2\nline 3\nline 4\nline 5\nline 6\nline 7\n",
            );

            let mut results = vec![
                create_search_result_with_replacement(
                    file_path.to_str().unwrap(),
                    1,
                    &[
                        ("line 1", LineEnding::Lf),
                        ("line 2", LineEnding::Lf),
                        ("line 3", LineEnding::Lf),
                    ],
                    "FIRST\n",
                ),
                create_search_result_with_replacement(
                    file_path.to_str().unwrap(),
                    2,
                    &[("line 2", LineEnding::Lf)],
                    "MIDDLE\n",
                ),
                create_search_result_with_replacement(
                    file_path.to_str().unwrap(),
                    4,
                    &[
                        ("line 4", LineEnding::Lf),
                        ("line 5", LineEnding::Lf),
                        ("line 6", LineEnding::Lf),
                    ],
                    "LAST\n",
                ),
            ];

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());
            assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
            assert!(matches!(
                results[1].replace_result,
                Some(ReplaceResult::Error(ref msg)) if msg.contains("Conflicts")
            ));
            assert_eq!(results[2].replace_result, Some(ReplaceResult::Success));

            assert_file_content(&file_path, "FIRST\nLAST\nline 7\n");
        }

        #[test]
        fn test_multiline_at_end_of_file() {
            let temp_dir = TempDir::new().unwrap();
            let file_path = create_test_file(
                &temp_dir,
                "test.txt",
                "line 1\nline 2\nline 3\nline 4\nline 5",
            );

            let mut results = vec![create_search_result_with_replacement(
                file_path.to_str().unwrap(),
                3,
                &[
                    ("line 3", LineEnding::Lf),
                    ("line 4", LineEnding::Lf),
                    ("line 5", LineEnding::None),
                ],
                "END", // No newline - replacement should not have trailing newline
            )];

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());
            assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));

            assert_file_content(&file_path, "line 1\nline 2\nEND");
        }

        #[test]
        fn test_multiline_no_newline_in_replacement() {
            let temp_dir = TempDir::new().unwrap();
            let file_path = create_test_file(
                &temp_dir,
                "test.txt",
                "line 1\nline 2\nline 3\nline 4\nline 5",
            );

            let mut results = vec![create_search_result_with_replacement(
                file_path.to_str().unwrap(),
                2,
                &[
                    ("line 2", LineEnding::Lf),
                    ("line 3", LineEnding::Lf),
                    ("line 4", LineEnding::Lf),
                ],
                "REPLACEMENT",
            )];

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());
            assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));

            // No newline after the replacement
            assert_file_content(&file_path, "line 1\nREPLACEMENTline 5");
        }

        #[test]
        fn test_multiple_multiline_with_gaps() {
            let temp_dir = TempDir::new().unwrap();
            let file_content = (1..=15)
                .map(|i| format!("line {i}"))
                .collect::<Vec<_>>()
                .join("\n")
                + "\n";
            let file_path = create_test_file(&temp_dir, "test.txt", &file_content);

            let mut results = vec![
                create_search_result_with_replacement(
                    file_path.to_str().unwrap(),
                    1,
                    &[("line 1", LineEnding::Lf), ("line 2", LineEnding::Lf)],
                    "A\n",
                ),
                create_search_result_with_replacement(
                    file_path.to_str().unwrap(),
                    5,
                    &[
                        ("line 5", LineEnding::Lf),
                        ("line 6", LineEnding::Lf),
                        ("line 7", LineEnding::Lf),
                    ],
                    "B\n",
                ),
                create_search_result_with_replacement(
                    file_path.to_str().unwrap(),
                    10,
                    &[
                        ("line 10", LineEnding::Lf),
                        ("line 11", LineEnding::Lf),
                        ("line 12", LineEnding::Lf),
                    ],
                    "C\n",
                ),
            ];

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());
            assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
            assert_eq!(results[1].replace_result, Some(ReplaceResult::Success));
            assert_eq!(results[2].replace_result, Some(ReplaceResult::Success));

            let expected = "A\nline 3\nline 4\nB\nline 8\nline 9\nC\nline 13\nline 14\nline 15\n";
            assert_file_content(&file_path, expected);
        }

        #[test]
        fn test_file_changed_multiline_validation() {
            let temp_dir = TempDir::new().unwrap();
            let file_path =
                create_test_file(&temp_dir, "test.txt", "line 1\nCHANGED\nline 3\nline 4\n");

            // Search result expects "line 2" but file has "CHANGED"
            let mut results = vec![create_search_result_with_replacement(
                file_path.to_str().unwrap(),
                1,
                &[
                    ("line 1", LineEnding::Lf),
                    ("line 2", LineEnding::Lf),
                    ("line 3", LineEnding::Lf),
                ],
                "REPLACED\n",
            )];

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());
            assert!(matches!(
                results[0].replace_result,
                Some(ReplaceResult::Error(ref msg)) if msg.contains("File changed")
            ));

            // File should remain unchanged
            assert_file_content(&file_path, "line 1\nCHANGED\nline 3\nline 4\n");
        }

        #[test]
        fn test_file_too_short_multiline() {
            let temp_dir = TempDir::new().unwrap();
            let file_path = create_test_file(&temp_dir, "test.txt", "line 1\nline 2\n");

            // Expects 4 lines but file only has 2
            let mut results = vec![create_search_result_with_replacement(
                file_path.to_str().unwrap(),
                1,
                &[
                    ("line 1", LineEnding::Lf),
                    ("line 2", LineEnding::Lf),
                    ("line 3", LineEnding::Lf),
                    ("line 4", LineEnding::Lf),
                ],
                "REPLACED\n",
            )];

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());
            // replace_result is None because we hit EOF - calculate_statistics will mark as error
            assert!(results[0].replace_result.is_none());

            // File should remain unchanged (we read partial content and wrote it back)
            assert_file_content(&file_path, "line 1\nline 2\n");
        }

        #[test]
        fn test_mixed_single_and_multiline() {
            let temp_dir = TempDir::new().unwrap();
            let file_path = create_test_file(
                &temp_dir,
                "test.txt",
                "line 1\nline 2\nline 3\nline 4\nline 5\nline 6\n",
            );

            let mut results = vec![
                create_search_result_with_replacement(
                    file_path.to_str().unwrap(),
                    1,
                    &[("line 1", LineEnding::Lf)],
                    "SINGLE\n",
                ),
                create_search_result_with_replacement(
                    file_path.to_str().unwrap(),
                    3,
                    &[
                        ("line 3", LineEnding::Lf),
                        ("line 4", LineEnding::Lf),
                        ("line 5", LineEnding::Lf),
                    ],
                    "MULTI\n",
                ),
                create_search_result_with_replacement(
                    file_path.to_str().unwrap(),
                    6,
                    &[("line 6", LineEnding::Lf)],
                    "SINGLE2\n",
                ),
            ];

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());
            assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
            assert_eq!(results[1].replace_result, Some(ReplaceResult::Success));
            assert_eq!(results[2].replace_result, Some(ReplaceResult::Success));

            assert_file_content(&file_path, "SINGLE\nline 2\nMULTI\nSINGLE2\n");
        }

        #[test]
        fn test_unsorted_input() {
            let temp_dir = TempDir::new().unwrap();
            let file_path = create_test_file(
                &temp_dir,
                "test.txt",
                "line 1\nline 2\nline 3\nline 4\nline 5\n",
            );

            // Provide replacements in reverse order (5, then 1-2)
            // Implementation should sort them and process correctly
            let mut results = vec![
                create_search_result_with_replacement(
                    file_path.to_str().unwrap(),
                    5,
                    &[("line 5", LineEnding::Lf)],
                    "LAST\n",
                ),
                create_search_result_with_replacement(
                    file_path.to_str().unwrap(),
                    1,
                    &[("line 1", LineEnding::Lf), ("line 2", LineEnding::Lf)],
                    "FIRST\n",
                ),
            ];

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());
            assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
            assert_eq!(results[1].replace_result, Some(ReplaceResult::Success));

            assert_file_content(&file_path, "FIRST\nline 3\nline 4\nLAST\n");
        }

        #[test]
        fn test_multiple_matches_same_line_no_conflict() {
            // Test that multiple matches on the same line with byte offsets don't conflict
            // "foo\nbar baz bar qux\nbar\nbux\n"
            //  0123 456789012345678 901234567
            //       ^     ^         ^
            //       4-6   12-14     20-22
            let temp_dir = TempDir::new().unwrap();
            let file_path =
                create_test_file(&temp_dir, "test.txt", "foo\nbar baz bar qux\nbar\nbux\n");

            // Use search_multiline to get real byte offsets
            let content = std::fs::read_to_string(&file_path).unwrap();
            let search = SearchType::Fixed("bar".to_string());
            let search_results = search_multiline(&content, &search, Some(&file_path));

            // Should find 3 matches: 2 on line 2, 1 on line 3
            assert_eq!(search_results.len(), 3);

            // First match: "bar" at bytes 4-7 on line 2 (exclusive end)
            assert_eq!(search_results[0].start_line_number(), 2);
            assert_eq!(search_results[0].end_line_number(), 2);
            assert_eq!(byte_range_bytes(&search_results[0]), (4, 7));
            assert_eq!(byte_range_content(&search_results[0]), "bar");

            // Second match: "bar" at bytes 12-15 on line 2 (same line!)
            assert_eq!(search_results[1].start_line_number(), 2);
            assert_eq!(search_results[1].end_line_number(), 2);
            assert_eq!(byte_range_bytes(&search_results[1]), (12, 15));
            assert_eq!(byte_range_content(&search_results[1]), "bar");

            // Third match: "bar" at bytes 20-23 on line 3
            assert_eq!(search_results[2].start_line_number(), 3);
            assert_eq!(search_results[2].end_line_number(), 3);
            assert_eq!(byte_range_bytes(&search_results[2]), (20, 23));
            assert_eq!(byte_range_content(&search_results[2]), "bar");

            // Convert to replacements
            let mut results: Vec<SearchResultWithReplacement> = search_results
                .into_iter()
                .map(|sr| SearchResultWithReplacement {
                    search_result: sr,
                    replacement: "REPLACED".to_string(),
                    replace_result: None,
                    preview_error: None,
                })
                .collect();

            // Attempt to replace - this will call mark_conflicting_replacements internally
            let result = replace_in_file(&mut results);
            assert!(result.is_ok());

            // All three should succeed (no conflicts due to non-overlapping byte offsets)
            assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
            assert_eq!(results[1].replace_result, Some(ReplaceResult::Success));
            assert_eq!(results[2].replace_result, Some(ReplaceResult::Success));

            // File should have all three replacements
            assert_file_content(
                &file_path,
                "foo\nREPLACED baz REPLACED qux\nREPLACED\nbux\n",
            );
        }

        #[test]
        fn test_multiple_matches_same_line_all_replaced() {
            // Test that multiple matches on the same line are all replaced correctly
            // when they have non-overlapping byte offsets
            let temp_dir = TempDir::new().unwrap();
            let file_path =
                create_test_file(&temp_dir, "test.txt", "foo\nbar baz bar qux\nbar\nbux\n");

            // Use search_multiline to get real byte offsets
            let content = std::fs::read_to_string(&file_path).unwrap();
            let search = SearchType::Fixed("bar".to_string());
            let search_results = search_multiline(&content, &search, Some(&file_path));

            // Should find 3 matches: 2 on line 2, 1 on line 3
            assert_eq!(search_results.len(), 3);

            // Verify byte offsets are correct
            assert_eq!(byte_range_bytes(&search_results[0]), (4, 7));
            assert_eq!(byte_range_bytes(&search_results[1]), (12, 15));
            assert_eq!(byte_range_bytes(&search_results[2]), (20, 23));

            // Convert to replacements
            let mut results: Vec<SearchResultWithReplacement> = search_results
                .into_iter()
                .map(|sr| SearchResultWithReplacement {
                    search_result: sr,
                    replacement: "REPLACED".to_string(),
                    replace_result: None,
                    preview_error: None,
                })
                .collect();

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());

            // All three should succeed (no conflicts due to non-overlapping byte offsets)
            assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
            assert_eq!(results[1].replace_result, Some(ReplaceResult::Success));
            assert_eq!(results[2].replace_result, Some(ReplaceResult::Success));

            // File should have all three replacements
            assert_file_content(
                &file_path,
                "foo\nREPLACED baz REPLACED qux\nREPLACED\nbux\n",
            );
        }
    }

    mod mark_conflicting_replacements_tests {
        use super::{super::mark_conflicting_replacements, *};
        use crate::search::{ByteRangeParams, Line};

        /// Create a `ByteRange` result for conflict detection testing.
        /// Since `mark_conflicting_replacements` only handles `ByteRange`, this always creates `ByteRange`.
        /// Uses fake line content where match spans from start of first line to end of last line.
        fn create_replacement_result(
            start_line: usize,
            end_line: usize,
            byte_start: usize,
            byte_end: usize,
        ) -> SearchResultWithReplacement {
            let content = format!("content-{byte_start}-{byte_end}");
            let lines: Vec<(usize, Line)> = (start_line..=end_line)
                .map(|line_num| {
                    (
                        line_num,
                        Line {
                            content: format!("line {line_num}"),
                            line_ending: LineEnding::Lf,
                        },
                    )
                })
                .collect();
            let last_line_content_len = lines.last().map_or(0, |(_, l)| l.content.len());
            SearchResultWithReplacement {
                search_result: SearchResult::new_byte_range(ByteRangeParams {
                    path: Some(PathBuf::from("test.txt")),
                    lines,
                    match_start_in_first_line: 0,
                    match_end_in_last_line: last_line_content_len,
                    byte_start,
                    byte_end,
                    content,
                    included: true,
                }),
                replacement: "REPLACED".to_string(),
                replace_result: None,
                preview_error: None,
            }
        }

        #[test]
        fn test_no_conflicts_sequential_byte_ranges() {
            // Sequential non-overlapping byte ranges: 0-9, 10-19, 20-29
            let mut results = vec![
                create_replacement_result(1, 1, 0, 9),
                create_replacement_result(2, 2, 10, 19),
                create_replacement_result(3, 3, 20, 29),
            ];

            mark_conflicting_replacements(&mut results);

            assert_eq!(results.len(), 3);
            assert_eq!(results[0].replace_result, None);
            assert_eq!(results[1].replace_result, None);
            assert_eq!(results[2].replace_result, None);
        }

        #[test]
        fn test_conflict_overlapping_byte_ranges() {
            // Overlapping byte ranges: 0-10 and 5-15 overlap
            let mut results = vec![
                create_replacement_result(1, 1, 0, 10),
                create_replacement_result(1, 1, 5, 15),
            ];

            mark_conflicting_replacements(&mut results);

            assert_eq!(results.len(), 2);
            assert_eq!(results[0].replace_result, None);
            assert_eq!(
                results[1].replace_result,
                Some(ReplaceResult::Error(
                    "Conflicts with previous replacement".to_owned()
                ))
            );
        }

        #[test]
        fn test_conflict_overlapping_multiline_byte_ranges() {
            // Two multiline results with overlapping byte ranges
            // First: bytes 0-17 (lines 1-3)
            // Second: bytes 6-23 (lines 2-4) - overlaps with first
            let mut results = vec![
                create_replacement_result(1, 3, 0, 17),
                create_replacement_result(2, 4, 6, 23),
            ];

            mark_conflicting_replacements(&mut results);

            assert_eq!(results.len(), 2);
            assert_eq!(results[0].replace_result, None);
            assert_eq!(
                results[1].replace_result,
                Some(ReplaceResult::Error(
                    "Conflicts with previous replacement".to_owned()
                ))
            );
        }

        #[test]
        fn test_no_conflict_adjacent_multiline_byte_ranges() {
            // Adjacent non-overlapping multiline byte ranges
            let mut results = vec![
                create_replacement_result(1, 3, 0, 17),
                create_replacement_result(4, 6, 18, 35),
            ];

            mark_conflicting_replacements(&mut results);

            assert_eq!(results.len(), 2);
            assert_eq!(results[0].replace_result, None);
            assert_eq!(results[1].replace_result, None);
        }

        #[test]
        fn test_byte_offsets_no_overlap_same_line() {
            let mut results = vec![
                create_replacement_result(1, 1, 0, 5),
                create_replacement_result(1, 1, 6, 10),
                create_replacement_result(1, 1, 11, 15),
            ];

            mark_conflicting_replacements(&mut results);

            assert_eq!(results.len(), 3);
            assert_eq!(results[0].replace_result, None);
            assert_eq!(results[1].replace_result, None);
            assert_eq!(results[2].replace_result, None);
        }

        #[test]
        fn test_byte_offsets_touching_no_conflict() {
            // Byte offsets are exclusive, so end=5 and start=5 are adjacent, not overlapping
            let mut results = vec![
                create_replacement_result(1, 1, 0, 5),
                create_replacement_result(1, 1, 5, 10),
            ];

            mark_conflicting_replacements(&mut results);

            assert_eq!(results.len(), 2);
            // Adjacent ranges should not conflict
            assert_eq!(results[0].replace_result, None);
            assert_eq!(results[1].replace_result, None);
        }

        #[test]
        fn test_byte_offsets_overlap_conflict() {
            let mut results = vec![
                create_replacement_result(1, 1, 0, 10),
                create_replacement_result(1, 1, 5, 15),
            ];

            mark_conflicting_replacements(&mut results);

            assert_eq!(results.len(), 2);
            assert_eq!(results[0].replace_result, None);
            assert_eq!(
                results[1].replace_result,
                Some(ReplaceResult::Error(
                    "Conflicts with previous replacement".to_owned()
                ))
            );
        }

        #[test]
        fn test_byte_offsets_across_lines() {
            let mut results = vec![
                create_replacement_result(1, 1, 0, 5),
                create_replacement_result(2, 2, 10, 15),
                create_replacement_result(2, 2, 16, 20),
            ];

            mark_conflicting_replacements(&mut results);

            assert_eq!(results.len(), 3);
            assert_eq!(results[0].replace_result, None);
            assert_eq!(results[1].replace_result, None);
            assert_eq!(results[2].replace_result, None);
        }

        #[test]
        fn test_sorting_by_byte_offset() {
            // Results provided out of order
            let mut results = vec![
                create_replacement_result(2, 2, 10, 15),
                create_replacement_result(1, 1, 5, 8),
                create_replacement_result(1, 1, 0, 3),
            ];

            mark_conflicting_replacements(&mut results);

            // After sorting by byte_start: 0-3, 5-8, 10-15
            assert_eq!(results.len(), 3);
            assert_eq!(byte_range_bytes(&results[0].search_result), (0, 3));
            assert_eq!(results[0].replace_result, None);

            assert_eq!(byte_range_bytes(&results[1].search_result), (5, 8));
            assert_eq!(results[1].replace_result, None);

            assert_eq!(byte_range_bytes(&results[2].search_result), (10, 15));
            assert_eq!(results[2].replace_result, None);
        }

        #[test]
        fn test_chain_of_overlapping_conflicts() {
            // With exclusive end: 0-10 and 5-15 overlap, but 0-10 and 10-20 are adjacent
            let mut results = vec![
                create_replacement_result(1, 1, 0, 10),
                create_replacement_result(1, 1, 5, 15),
                create_replacement_result(1, 2, 10, 20),
            ];

            mark_conflicting_replacements(&mut results);

            assert_eq!(results.len(), 3);
            // First succeeds
            assert_eq!(results[0].replace_result, None);
            // Second conflicts (5-15 overlaps with 0-10 at bytes 5-9)
            assert_eq!(
                results[1].replace_result,
                Some(ReplaceResult::Error(
                    "Conflicts with previous replacement".to_owned()
                ))
            );
            // Third does NOT conflict (10-20 starts exactly where 0-10 ends, they're adjacent)
            assert_eq!(results[2].replace_result, None);
        }

        #[test]
        fn test_empty_results() {
            let mut results: Vec<SearchResultWithReplacement> = vec![];
            mark_conflicting_replacements(&mut results);
            assert_eq!(results.len(), 0);
        }

        #[test]
        fn test_single_result() {
            let mut results = vec![create_replacement_result(1, 1, 0, 10)];
            mark_conflicting_replacements(&mut results);
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].replace_result, None);
        }
    }

    mod non_utf8_tests {
        use super::*;
        use crate::{encoding, replace::replacements_in, search::search_file};
        use encoding_rs::SHIFT_JIS;
        use fancy_regex::Regex as FancyRegex;

        fn shift_jis(text: &str) -> Vec<u8> {
            let (bytes, _, had_errors) = SHIFT_JIS.encode(text);
            assert!(!had_errors);
            bytes.into_owned()
        }

        /// `Shift_JIS` text, followed by a line containing "needle" that can't be decoded: the
        /// bytes `ED 40` decode to a character that encodes back to `FA 5C`, so the line doesn't
        /// round-trip
        fn shift_jis_with_opaque_line() -> Vec<u8> {
            let mut bytes = shift_jis(
                "これは日本語のテキストです。needle\r\n日本語の文章を検索して置換します。\n",
            );
            bytes.extend(b"\xed\x40 needle\n");
            bytes.extend(shift_jis("最後の行です。needle\n"));
            bytes
        }

        fn search_and_replace(
            path: &Path,
            search: &SearchType,
            replace: &str,
            multiline: bool,
        ) -> Vec<SearchResultWithReplacement> {
            let mut results: Vec<_> = search_file(path, search, multiline)
                .unwrap()
                .into_iter()
                .map(|r| add_replacement(r, search, replace).unwrap())
                .collect();
            replace_in_file(&mut results).unwrap();
            results
        }

        #[test]
        fn test_search_and_replace_mixed_file() {
            let temp_dir = TempDir::new().unwrap();
            let file_path = temp_dir.path().join("mixed.txt");
            std::fs::write(
                &file_path,
                [
                    "café crème mini\n".as_bytes(),
                    b"d\xe9j\xe0 vu mini\r\n",
                    b"ascii mini\n",
                ]
                .concat(),
            )
            .unwrap();

            for multiline in [false, true] {
                let original = std::fs::read(&file_path).unwrap();
                let results =
                    search_and_replace(&file_path, &fixed_search("mini"), "été", multiline);
                assert_eq!(results.len(), 3);
                assert!(
                    results
                        .iter()
                        .all(|r| r.replace_result == Some(ReplaceResult::Success))
                );
                // Each line keeps its encoding, and the ASCII line uses UTF-8 like the rest of
                // the file
                assert_eq!(
                    std::fs::read(&file_path).unwrap(),
                    [
                        "café crème été\n".as_bytes(),
                        b"d\xe9j\xe0 vu \xe9t\xe9\r\n",
                        "ascii été\n".as_bytes(),
                    ]
                    .concat()
                );
                std::fs::write(&file_path, original).unwrap();
            }
        }

        #[test]
        fn test_opaque_lines_are_not_searched_or_modified() {
            let temp_dir = TempDir::new().unwrap();
            let file_path = temp_dir.path().join("shift_jis.txt");
            let original = shift_jis_with_opaque_line();
            std::fs::write(&file_path, &original).unwrap();

            for multiline in [false, true] {
                let results =
                    search_and_replace(&file_path, &fixed_search("needle"), "置換", multiline);
                assert_eq!(
                    results
                        .iter()
                        .map(|r| r.search_result.start_line_number())
                        .collect::<Vec<_>>(),
                    [1, 4],
                    "multiline={multiline}"
                );
                let mut expected = shift_jis(
                    "これは日本語のテキストです。置換\r\n日本語の文章を検索して置換します。\n",
                );
                expected.extend(b"\xed\x40 needle\n");
                expected.extend(shift_jis("最後の行です。置換\n"));
                assert_eq!(std::fs::read(&file_path).unwrap(), expected);
                std::fs::write(&file_path, &original).unwrap();
            }
        }

        #[test]
        fn test_multiline_match_joining_opaque_line_is_excluded() {
            let temp_dir = TempDir::new().unwrap();
            let file_path = temp_dir.path().join("shift_jis.txt");
            let original = shift_jis_with_opaque_line();
            std::fs::write(&file_path, &original).unwrap();

            // Replacing the line ending before the opaque line would join them, so only the
            // other line ending matches
            let results = search_and_replace(&file_path, &regex_search("needle\n"), "", true);
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].search_result.start_line_number(), 4);
            let mut expected = shift_jis(
                "これは日本語のテキストです。needle\r\n日本語の文章を検索して置換します。\n",
            );
            expected.extend(b"\xed\x40 needle\n");
            expected.extend(shift_jis("最後の行です。"));
            assert_eq!(std::fs::read(&file_path).unwrap(), expected);
        }

        #[test]
        fn test_replacements_in_matches_replace_all_if_match() {
            let cases = [
                ("aaaaa", fixed_search("aa"), "b"),
                ("one two\nthree", fixed_search("\n"), " "),
                ("no match", fixed_search("xyz"), "b"),
                ("", fixed_search("a"), "b"),
                ("abc", regex_search("x*"), "-"),
                ("a@b c@d", regex_search(r"(\w)@(\w)"), "$2 at $1"),
                ("line1\nline2\n", regex_search(r"(?m)^"), "> "),
                ("café résumé", regex_search(r"\w+"), "[$0]"),
                (
                    "foo-123-bar foo-4-baz",
                    SearchType::PatternAdvanced(
                        FancyRegex::new(r"(?<=foo-)(\d+)(?=-bar)").unwrap(),
                    ),
                    "<$1>",
                ),
                (
                    "aabbcd",
                    SearchType::PatternAdvanced(FancyRegex::new(r"(\w)\1").unwrap()),
                    "$1",
                ),
            ];
            for (haystack, search, replace) in cases {
                let replacements = replacements_in(haystack, &search, replace).unwrap();
                let replaced = encoding::decode(haystack.as_bytes().to_vec())
                    .apply_replacements(&replacements)
                    .unwrap();
                assert!(replaced.outcomes.iter().all(Result::is_ok));
                let expected = replace_all_if_match(haystack, &search, replace)
                    .unwrap_or_else(|| haystack.to_owned());
                assert_eq!(
                    String::from_utf8(replaced.bytes).unwrap(),
                    expected,
                    "haystack={haystack:?}, search={search:?}"
                );
            }
        }
    }

    mod byte_mode_replace_tests {
        use super::*;
        use crate::search::{ByteRangeParams, Line};

        fn create_test_file(dir: &TempDir, name: &str, content: &str) -> PathBuf {
            let path = dir.path().join(name);
            std::fs::write(&path, content).unwrap();
            path
        }

        fn assert_file_content(path: &Path, expected: &str) {
            let actual = std::fs::read_to_string(path).unwrap();
            assert_eq!(actual, expected, "File content mismatch");
        }

        fn create_byte_range_result(
            path: &str,
            start_line: usize,
            end_line: usize,
            byte_start: usize,
            byte_end: usize,
            content: &str,
            replacement: &str,
        ) -> SearchResultWithReplacement {
            let lines: Vec<(usize, Line)> = (start_line..=end_line)
                .map(|line_num| {
                    (
                        line_num,
                        Line {
                            content: format!("line {line_num}"),
                            line_ending: LineEnding::Lf,
                        },
                    )
                })
                .collect();
            let last_line_content_len = lines.last().map_or(0, |(_, l)| l.content.len());
            SearchResultWithReplacement {
                search_result: SearchResult::new_byte_range(ByteRangeParams {
                    path: Some(PathBuf::from(path)),
                    lines,
                    match_start_in_first_line: 0,
                    match_end_in_last_line: last_line_content_len,
                    byte_start,
                    byte_end,
                    content: content.to_string(),
                    included: true,
                }),
                replacement: replacement.to_string(),
                replace_result: None,
                preview_error: None,
            }
        }

        #[test]
        fn test_byte_mode_happy_path_single_replacement() {
            let temp_dir = TempDir::new().unwrap();
            let file_path = create_test_file(&temp_dir, "test.txt", "hello world");

            // Replace "world" (bytes 6-11, exclusive end) with "rust"
            let mut results = vec![create_byte_range_result(
                file_path.to_str().unwrap(),
                1,
                1,
                6,
                11,
                "world",
                "rust",
            )];

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());
            assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
            assert_file_content(&file_path, "hello rust");
        }

        #[test]
        fn test_byte_mode_happy_path_multiple_replacements() {
            let temp_dir = TempDir::new().unwrap();
            // "foo bar baz qux" - bytes: foo=0-3, bar=4-7, baz=8-11, qux=12-15 (exclusive end)
            let file_path = create_test_file(&temp_dir, "test.txt", "foo bar baz qux");

            let mut results = vec![
                create_byte_range_result(file_path.to_str().unwrap(), 1, 1, 0, 3, "foo", "AAA"),
                create_byte_range_result(file_path.to_str().unwrap(), 1, 1, 8, 11, "baz", "CCC"),
                create_byte_range_result(file_path.to_str().unwrap(), 1, 1, 12, 15, "qux", "DDD"),
            ];

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());
            assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
            assert_eq!(results[1].replace_result, Some(ReplaceResult::Success));
            assert_eq!(results[2].replace_result, Some(ReplaceResult::Success));
            assert_file_content(&file_path, "AAA bar CCC DDD");
        }

        #[test]
        fn test_byte_mode_replacement_at_start() {
            let temp_dir = TempDir::new().unwrap();
            let file_path = create_test_file(&temp_dir, "test.txt", "hello world");

            // Replace "hello" (bytes 0-5, exclusive end) with "hi"
            let mut results = vec![create_byte_range_result(
                file_path.to_str().unwrap(),
                1,
                1,
                0,
                5,
                "hello",
                "hi",
            )];

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());
            assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
            assert_file_content(&file_path, "hi world");
        }

        #[test]
        fn test_byte_mode_zero_length_insertion() {
            let temp_dir = TempDir::new().unwrap();
            let file_path = create_test_file(&temp_dir, "test.txt", "hello world");

            let mut results = vec![SearchResultWithReplacement {
                search_result: SearchResult::new_byte_range(ByteRangeParams {
                    path: Some(file_path.clone()),
                    lines: vec![(
                        1,
                        Line {
                            content: "hello world".to_string(),
                            line_ending: LineEnding::Lf,
                        },
                    )],
                    match_start_in_first_line: 5,
                    match_end_in_last_line: 5,
                    byte_start: 5,
                    byte_end: 5, // zero-length match
                    content: "".to_string(),
                    included: true,
                }),
                replacement: "X".to_string(),
                replace_result: None,
                preview_error: None,
            }];

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());
            assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
            assert_file_content(&file_path, "helloX world");
        }

        #[test]
        fn test_byte_mode_replacement_at_end() {
            let temp_dir = TempDir::new().unwrap();
            let file_path = create_test_file(&temp_dir, "test.txt", "hello world");

            // Replace "world" (bytes 6-11, exclusive end) with "everyone"
            let mut results = vec![create_byte_range_result(
                file_path.to_str().unwrap(),
                1,
                1,
                6,
                11,
                "world",
                "everyone",
            )];

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());
            assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
            assert_file_content(&file_path, "hello everyone");
        }

        #[test]
        fn test_byte_mode_file_content_changed() {
            let temp_dir = TempDir::new().unwrap();
            let file_path = create_test_file(&temp_dir, "test.txt", "hello world");

            // Create result expecting "world" but file has different content at that position
            // We'll manually overwrite the file to simulate a change
            let mut results = vec![create_byte_range_result(
                file_path.to_str().unwrap(),
                1,
                1,
                6,
                11,
                "world", // Expected
                "rust",
            )];

            // Change the file content before replacement
            std::fs::write(&file_path, "hello earth").unwrap();

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());
            assert!(matches!(
                &results[0].replace_result,
                Some(ReplaceResult::Error(msg)) if msg == crate::replace::FILE_CHANGED_ERROR
            ));
            // File should have original (changed) content preserved
            assert_file_content(&file_path, "hello earth");
        }

        #[test]
        fn test_byte_mode_file_fully_truncated_single_replacement() {
            let temp_dir = TempDir::new().unwrap();
            let file_path = create_test_file(&temp_dir, "test.txt", "hello world");

            // Create result expecting bytes 6-11 ("world", exclusive end)
            let mut results = vec![create_byte_range_result(
                file_path.to_str().unwrap(),
                1,
                1,
                6,
                11,
                "world",
                "rust",
            )];

            // Truncate file to only "hello" (5 bytes + null at position 5 would be beyond)
            std::fs::write(&file_path, "hello").unwrap();

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());
            // replace_result is None because we hit EOF - calculate_statistics will mark as error
            assert!(results[0].replace_result.is_none());
            // File should remain as truncated (we write what we could read)
            assert_file_content(&file_path, "hello");
        }

        #[test]
        fn test_byte_mode_file_partially_truncated_single_replacement() {
            let temp_dir = TempDir::new().unwrap();
            let file_path = create_test_file(&temp_dir, "test.txt", "hello world hi world");

            let mut results = vec![
                create_byte_range_result(file_path.to_str().unwrap(), 1, 1, 6, 11, "world", "rust"),
                create_byte_range_result(
                    file_path.to_str().unwrap(),
                    1,
                    1,
                    15,
                    20,
                    "world",
                    "blah",
                ),
            ];

            std::fs::write(&file_path, "hello world hi wo").unwrap();

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());
            assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
            // Second result is None because we hit EOF - calculate_statistics will mark as error
            assert!(results[1].replace_result.is_none());
            // File should remain as truncated (we write what we could read)
            assert_file_content(&file_path, "hello rust hi wo");
        }

        #[test]
        fn test_byte_mode_file_truncated_partial_match() {
            let temp_dir = TempDir::new().unwrap();
            let file_path = create_test_file(&temp_dir, "test.txt", "hello world test");

            // Create result expecting bytes 6-11 ("world", exclusive end)
            let mut results = vec![create_byte_range_result(
                file_path.to_str().unwrap(),
                1,
                1,
                6,
                11,
                "world",
                "rust",
            )];

            // Truncate file to "hello wo" (8 bytes) - partial match
            std::fs::write(&file_path, "hello wo").unwrap();

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());
            // replace_result is None because we hit EOF - calculate_statistics will mark as error
            assert!(results[0].replace_result.is_none());
            // File should have "hello" + whatever was read ("wo")
            assert_file_content(&file_path, "hello wo");
        }

        #[test]
        fn test_byte_mode_file_truncated_multiple_replacements() {
            let temp_dir = TempDir::new().unwrap();
            // "foo bar baz qux" - bytes: foo=0-3, bar=4-7, baz=8-11, qux=12-15 (exclusive end)
            let file_path = create_test_file(&temp_dir, "test.txt", "foo bar baz qux");

            let mut results = vec![
                create_byte_range_result(file_path.to_str().unwrap(), 1, 1, 0, 3, "foo", "AAA"),
                create_byte_range_result(file_path.to_str().unwrap(), 1, 1, 8, 11, "baz", "CCC"),
                create_byte_range_result(file_path.to_str().unwrap(), 1, 1, 12, 15, "qux", "DDD"),
            ];

            // Truncate file after "foo bar " (8 bytes) - first replacement succeeds,
            // second is partially there, third is gone
            std::fs::write(&file_path, "foo bar b").unwrap();

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());
            // First replacement should succeed
            assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
            // Second and third replacements are None (EOF hit during second, third never processed)
            assert!(results[1].replace_result.is_none());
            assert!(results[2].replace_result.is_none());
            // File should have first replacement + copied bytes + partial read bytes
            assert_file_content(&file_path, "AAA bar b");
        }

        #[test]
        fn test_byte_mode_first_replacement_succeeds_second_content_changed() {
            let temp_dir = TempDir::new().unwrap();
            let file_path = create_test_file(&temp_dir, "test.txt", "foo bar baz");

            let mut results = vec![
                create_byte_range_result(file_path.to_str().unwrap(), 1, 1, 0, 3, "foo", "AAA"),
                create_byte_range_result(file_path.to_str().unwrap(), 1, 1, 8, 11, "baz", "CCC"),
            ];

            // Change content at second match position
            std::fs::write(&file_path, "foo bar qux").unwrap();

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());
            // First replacement should succeed
            assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
            // Second replacement should fail (content mismatch)
            assert!(matches!(
                &results[1].replace_result,
                Some(ReplaceResult::Error(msg)) if msg == crate::replace::FILE_CHANGED_ERROR
            ));
            // File should have first replacement + original (changed) content preserved
            assert_file_content(&file_path, "AAA bar qux");
        }

        #[test]
        fn test_byte_mode_replacement_with_different_length() {
            let temp_dir = TempDir::new().unwrap();
            let file_path = create_test_file(&temp_dir, "test.txt", "hello world");

            // Replace "world" (5 chars) with "everyone" (8 chars), bytes 6-11 exclusive
            let mut results = vec![create_byte_range_result(
                file_path.to_str().unwrap(),
                1,
                1,
                6,
                11,
                "world",
                "everyone",
            )];

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());
            assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
            assert_file_content(&file_path, "hello everyone");
        }

        #[test]
        fn test_byte_mode_multiline_replacement() {
            let temp_dir = TempDir::new().unwrap();
            // "line1\nline2\nline3\n" - line1\n = 0-6, line2\n = 6-12, line3\n = 12-18 (exclusive end)
            let file_path = create_test_file(&temp_dir, "test.txt", "line1\nline2\nline3\n");

            // Replace "line2\n" (bytes 6-12, exclusive end) with "REPLACED\n"
            let mut results = vec![create_byte_range_result(
                file_path.to_str().unwrap(),
                2,
                2,
                6,
                12,
                "line2\n",
                "REPLACED\n",
            )];

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());
            assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
            assert_file_content(&file_path, "line1\nREPLACED\nline3\n");
        }

        #[test]
        fn test_byte_mode_spanning_multiple_lines() {
            let temp_dir = TempDir::new().unwrap();
            // "line1\nline2\nline3\n"
            let file_path = create_test_file(&temp_dir, "test.txt", "line1\nline2\nline3\n");

            // Replace bytes spanning lines 1-2 (bytes 0-12, exclusive end = "line1\nline2\n")
            let mut results = vec![create_byte_range_result(
                file_path.to_str().unwrap(),
                1,
                2,
                0,
                12,
                "line1\nline2\n",
                "REPLACED\n",
            )];

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());
            assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
            assert_file_content(&file_path, "REPLACED\nline3\n");
        }

        #[test]
        fn test_byte_mode_empty_file() {
            let temp_dir = TempDir::new().unwrap();
            let file_path = create_test_file(&temp_dir, "test.txt", "hello");

            // Create result expecting bytes 0-5 ("hello", exclusive end)
            let mut results = vec![create_byte_range_result(
                file_path.to_str().unwrap(),
                1,
                1,
                0,
                5,
                "hello",
                "world",
            )];

            // Empty the file
            std::fs::write(&file_path, "").unwrap();

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());
            // replace_result is None because we hit EOF - calculate_statistics will mark as error
            assert!(results[0].replace_result.is_none());
            // File should remain empty
            assert_file_content(&file_path, "");
        }

        #[test]
        fn test_byte_mode_preserves_trailing_content() {
            let temp_dir = TempDir::new().unwrap();
            let file_path = create_test_file(&temp_dir, "test.txt", "hello world and more");

            // Replace only "world" (bytes 6-11, exclusive end), should preserve " and more"
            let mut results = vec![create_byte_range_result(
                file_path.to_str().unwrap(),
                1,
                1,
                6,
                11,
                "world",
                "rust",
            )];

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());
            assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
            assert_file_content(&file_path, "hello rust and more");
        }

        #[test]
        fn test_byte_mode_empty_replacement() {
            let temp_dir = TempDir::new().unwrap();
            let file_path = create_test_file(&temp_dir, "test.txt", "hello world");

            // Replace "world" with empty string, bytes 6-11 (exclusive end)
            let mut results = vec![create_byte_range_result(
                file_path.to_str().unwrap(),
                1,
                1,
                6,
                11,
                "world",
                "",
            )];

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());
            assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
            assert_file_content(&file_path, "hello ");
        }

        #[test]
        fn test_byte_mode_unicode_content() {
            let temp_dir = TempDir::new().unwrap();
            // "hello 世界 test" - 世界 starts at byte 6, each char is 3 bytes
            // h=0, e=1, l=2, l=3, o=4, space=5, 世=6-8, 界=9-11, space=12, t=13, e=14, s=15, t=16
            let file_path = create_test_file(&temp_dir, "test.txt", "hello 世界 test");

            // Replace "世界" (bytes 6-12, exclusive end) with "world"
            let mut results = vec![create_byte_range_result(
                file_path.to_str().unwrap(),
                1,
                1,
                6,
                12,
                "世界",
                "world",
            )];

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());
            assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
            assert_file_content(&file_path, "hello world test");
        }

        #[test]
        fn test_byte_mode_unicode_replacement() {
            let temp_dir = TempDir::new().unwrap();
            let file_path = create_test_file(&temp_dir, "test.txt", "hello world test");

            // Replace "world" (bytes 6-11, exclusive end) with "世界"
            let mut results = vec![create_byte_range_result(
                file_path.to_str().unwrap(),
                1,
                1,
                6,
                11,
                "world",
                "世界",
            )];

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());
            assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
            assert_file_content(&file_path, "hello 世界 test");
        }

        #[test]
        fn test_byte_mode_multiple_unicode_replacements() {
            let temp_dir = TempDir::new().unwrap();
            // "aaa bbb ccc" - a=0-3, space=3, b=4-7, space=7, c=8-11 (exclusive end)
            let file_path = create_test_file(&temp_dir, "test.txt", "aaa bbb ccc");

            let mut results = vec![
                create_byte_range_result(file_path.to_str().unwrap(), 1, 1, 0, 3, "aaa", "日"),
                create_byte_range_result(file_path.to_str().unwrap(), 1, 1, 4, 7, "bbb", "本"),
                create_byte_range_result(file_path.to_str().unwrap(), 1, 1, 8, 11, "ccc", "語"),
            ];

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());
            assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
            assert_eq!(results[1].replace_result, Some(ReplaceResult::Success));
            assert_eq!(results[2].replace_result, Some(ReplaceResult::Success));
            assert_file_content(&file_path, "日 本 語");
        }

        #[test]
        fn test_byte_mode_non_utf8_file() {
            let temp_dir = TempDir::new().unwrap();
            let file_path = temp_dir.path().join("latin1.txt");
            // "déjà mini ici" in Windows-1252
            std::fs::write(&file_path, b"d\xe9j\xe0 mini ici").unwrap();

            // Byte offsets are relative to the decoded (UTF-8) text, as produced by the search:
            // "déjà " is 7 bytes in UTF-8, so "mini" is 7-11 and "ici" is 12-15
            let mut results = vec![
                create_byte_range_result(file_path.to_str().unwrap(), 1, 1, 7, 11, "mini", "été"),
                create_byte_range_result(file_path.to_str().unwrap(), 1, 1, 12, 15, "ici", "世界"),
            ];

            let result = replace_in_file(&mut results);
            assert!(result.is_ok());
            assert_eq!(results[0].replace_result, Some(ReplaceResult::Success));
            assert!(matches!(
                &results[1].replace_result,
                Some(ReplaceResult::Error(e)) if e.contains("can't be represented")
            ));
            assert_eq!(
                std::fs::read(&file_path).unwrap(),
                b"d\xe9j\xe0 \xe9t\xe9 ici"
            );
        }
    }
}
