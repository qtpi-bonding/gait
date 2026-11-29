use std::io::{Read as _, Seek as _, Write as _};
use std::path::{Path, PathBuf};

/// The single model-facing budget for every textual tool result. Complete
/// output is always retained in a session full-output file; this only bounds what is
/// copied into the event log and the next provider request.
pub(crate) const MODEL_TOOL_OUTPUT_MAX_BYTES: usize = 40 * 1024;

const FULL_OUTPUT_MARKER_PREFIX: &str = "[full output: ";
const FULL_OUTPUT_ID_PREFIX_CHARS: usize = 8;
const SECTION_SEPARATOR_BYTES: usize = "\n\n".len();

/// The Code Mode output limit in bytes.
pub(crate) fn code_mode_max_output_bytes() -> usize {
    #[cfg(feature = "code-mode")]
    {
        gait_codemode::Limits::default().max_output_bytes
    }
    #[cfg(not(feature = "code-mode"))]
    {
        4 * 1024 * 1024
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct FullOutput {
    pub path: PathBuf,
    pub bytes: u64,
}

/// The one output file of one tool call, created by the spine, which keeps the handle for the whole call.
pub(crate) struct OutputCapture {
    path: PathBuf,
    file: std::fs::File,
    marker: String,
}

impl OutputCapture {
    pub(crate) fn create(path: PathBuf) -> std::io::Result<Self> {
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)?;
        let marker = format!("gait-output-unused-{}", uuid::Uuid::new_v4().simple());
        file.write_all(marker.as_bytes())?;
        Ok(Self { path, file, marker })
    }
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
    fn finish(&self, original: &serde_json::Value) -> std::io::Result<(std::fs::File, FullOutput)> {
        let (mut opened, metadata) = open_output(&self.path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let held = self.file.metadata()?;
            if metadata.dev() != held.dev() || metadata.ino() != held.ino() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "tool output file was replaced during the call",
                ));
            }
        }
        let mut probe = Vec::new();
        std::io::Read::by_ref(&mut opened)
            .take(self.marker.len() as u64 + 1)
            .read_to_end(&mut probe)?;
        if probe == self.marker.as_bytes() {
            let text = match original {
                serde_json::Value::String(s) => s.clone(),
                value => canonical_json(value).to_string(),
            };
            self.file.set_len(0)?;
            (&self.file).rewind()?;
            (&self.file).write_all(text.as_bytes())?;
            (&self.file).flush()?;
            opened.rewind()?;
            let bytes = self.file.metadata()?.len();
            return Ok((
                opened,
                FullOutput {
                    path: self.path.clone(),
                    bytes,
                },
            ));
        }
        Ok((
            opened,
            FullOutput {
                path: self.path.clone(),
                bytes: metadata.len(),
            },
        ))
    }
}

impl Drop for OutputCapture {
    fn drop(&mut self) {
        let mut bytes = Vec::new();
        if self.file.rewind().is_ok()
            && std::io::Read::by_ref(&mut self.file)
                .take(self.marker.len() as u64 + 1)
                .read_to_end(&mut bytes)
                .is_ok()
            && bytes == self.marker.as_bytes()
        {
            let _ = self.file.set_len(0);
        }
    }
}

/// The one function that opens a tool output file for reading, both in the spine
/// and in the partial-output preview.
fn open_output(path: &Path) -> std::io::Result<(std::fs::File, std::fs::Metadata)> {
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;
    #[cfg(not(unix))]
    if std::fs::symlink_metadata(path)?.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "tool output is not a regular file",
        ));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY);
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "tool output is not a regular file",
        ));
    }
    Ok((file, metadata))
}

pub(crate) fn prepare_tool_output_path(
    gait_dir: &Path,
    session_id: &str,
    tool_name: &str,
) -> std::io::Result<PathBuf> {
    let call_id = uuid::Uuid::new_v4().simple().to_string();
    let dir = crate::session::live::outputs_dir(gait_dir, session_id)
        .join("tools")
        .join(&call_id[..FULL_OUTPUT_ID_PREFIX_CHARS]);
    std::fs::create_dir_all(&dir)?;
    let safe_name: String = tool_name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let safe_name = if safe_name.is_empty() {
        "tool"
    } else {
        &safe_name
    };
    Ok(dir.join(format!("{safe_name}.txt")))
}

pub(crate) fn full_output_for_existing(path: PathBuf) -> std::io::Result<FullOutput> {
    let bytes = std::fs::metadata(&path)?.len();
    Ok(FullOutput { path, bytes })
}

pub(crate) fn archive_text(path: PathBuf, text: &str) -> std::io::Result<FullOutput> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::File::create(&path)?;
    file.write_all(text.as_bytes())?;
    file.flush()?;
    full_output_for_existing(path)
}

/// Proto Struct fields are map-backed and do not preserve the insertion order
/// of an originating serde_json object. Sort object keys recursively so the
/// archived representation of the same structured value is stable across runs.
fn canonical_json(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Array(values) => {
            serde_json::Value::Array(values.iter().map(canonical_json).collect())
        }
        serde_json::Value::Object(object) => {
            let mut entries = object.iter().collect::<Vec<_>>();
            entries.sort_unstable_by_key(|(key, _)| (*key).clone());
            serde_json::Value::Object(
                entries
                    .into_iter()
                    .map(|(key, value)| (key.clone(), canonical_json(value)))
                    .collect(),
            )
        }
        value => value.clone(),
    }
}

pub(crate) fn full_output_marker(full_output: &FullOutput) -> String {
    format!(
        "[full output: {} ({} bytes)]",
        full_output.path.display(),
        full_output.bytes
    )
}

pub(crate) fn full_output_ref_from_text(
    text: &str,
    gait_dir: &Path,
    session_id: &str,
) -> Option<FullOutput> {
    let start = text.rfind(FULL_OUTPUT_MARKER_PREFIX)? + FULL_OUTPUT_MARKER_PREFIX.len();
    let remainder = &text[start..];
    let (path, suffix) = remainder.rsplit_once(" (")?;
    let bytes = suffix.strip_suffix(" bytes)]")?.parse::<u64>().ok()?;
    let path = PathBuf::from(path);
    let root = crate::session::live::outputs_dir(gait_dir, session_id);
    if !path.is_absolute()
        || path.components().any(|component| {
            matches!(
                component,
                std::path::Component::ParentDir | std::path::Component::CurDir
            )
        })
        || !path.starts_with(&root)
    {
        return None;
    }
    Some(FullOutput { path, bytes })
}

/// Recover a full-output file emitted by this module from model-facing text. Only an
/// existing file inside the current session's output root is trusted.
pub(crate) fn full_output_from_text(
    text: &str,
    gait_dir: &Path,
    session_id: &str,
) -> Option<FullOutput> {
    let full_output = full_output_ref_from_text(text, gait_dir, session_id)?;
    let (_file, metadata) = open_output(&full_output.path).ok()?;
    if metadata.len() != full_output.bytes {
        return None;
    }
    Some(full_output)
}

pub(crate) fn full_output_from_value(
    value: &serde_json::Value,
    gait_dir: &Path,
    session_id: &str,
) -> Option<FullOutput> {
    let text = value
        .get("output")
        .and_then(serde_json::Value::as_str)
        .or_else(|| value.as_str())?;
    full_output_from_text(text, gait_dir, session_id)
}

/// Recover the hand-finalized full-output reference without touching the
/// filesystem. The sealed brain uses this only after a RelaySynapse response;
/// the hand generated the last marker after archiving the complete output.
pub(crate) fn full_output_ref_from_value(
    value: &serde_json::Value,
    gait_dir: &Path,
    session_id: &str,
) -> Option<FullOutput> {
    let text = value
        .get("output")
        .and_then(serde_json::Value::as_str)
        .or_else(|| value.as_str())?;
    full_output_ref_from_text(text, gait_dir, session_id)
}

/// Read the head, omission marker, and tail using a byte budget for the file
/// reads. The lossy conversion may expand the resulting text beyond `budget`.
fn read_full_output_preview_unbounded(
    file: &mut std::fs::File,
    full_output: &FullOutput,
    budget: usize,
) -> std::io::Result<String> {
    if full_output.bytes as usize <= budget {
        file.rewind()?;
        let mut bytes = Vec::new();
        file.take(full_output.bytes).read_to_end(&mut bytes)?;
        return Ok(String::from_utf8_lossy(&bytes).into_owned());
    }

    let mut retained_budget = budget;
    loop {
        let omitted = full_output.bytes.saturating_sub(retained_budget as u64);
        let marker_len = format!("\n... {omitted} bytes omitted ...\n").len();
        let adjusted = budget.saturating_sub(marker_len);
        if adjusted == retained_budget {
            break;
        }
        retained_budget = adjusted;
    }
    let head_budget = retained_budget / 2;
    let tail_budget = retained_budget.saturating_sub(head_budget);
    let omitted = full_output
        .bytes
        .saturating_sub((head_budget + tail_budget) as u64);
    let marker = format!("\n... {omitted} bytes omitted ...\n");
    file.rewind()?;
    let mut head = vec![0; head_budget];
    file.read_exact(&mut head)?;
    file.seek(std::io::SeekFrom::Start(
        full_output.bytes - tail_budget as u64,
    ))?;
    let mut tail = vec![0; tail_budget];
    file.read_exact(&mut tail)?;
    Ok(format!(
        "{}{}{}",
        String::from_utf8_lossy(&head),
        marker,
        String::from_utf8_lossy(&tail)
    ))
}

fn read_full_output_preview(
    file: &mut std::fs::File,
    full_output: &FullOutput,
    budget: usize,
) -> std::io::Result<String> {
    let mut preview = read_full_output_preview_unbounded(file, full_output, budget)?;
    while preview.len() > budget {
        preview.pop();
    }
    Ok(preview)
}

pub(crate) fn text_head_tail(text: &str, budget: usize) -> String {
    if text.len() <= budget {
        return text.to_string();
    }
    let marker = format!(
        "\n... {} bytes omitted ...\n",
        text.len().saturating_sub(budget)
    );
    if marker.len() >= budget {
        return marker.chars().take(budget).collect();
    }
    let retained = budget.saturating_sub(marker.len());
    let mut head_end = retained / 2;
    while head_end > 0 && !text.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = text.len().saturating_sub(retained.saturating_sub(head_end));
    while tail_start < text.len() && !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    format!("{}{}{}", &text[..head_end], marker, &text[tail_start..])
}

/// A script's error for a failed call that left partial output in `path`.
pub(crate) fn failure_with_partial_output(what: &str, path: &Path, max_bytes: usize) -> String {
    let unreadable = || {
        text_head_tail(
            &format!(
                "{what}\n[partial output at {} could not be read]",
                path.display()
            ),
            max_bytes,
        )
    };
    let (mut file, metadata) = match open_output(path) {
        Ok(opened) => opened,
        Err(_) => return unreadable(),
    };
    let bytes = metadata.len();
    let full = FullOutput {
        path: path.to_path_buf(),
        bytes,
    };
    let header = format!(
        "{what}\n[partial output: {} ({} bytes)]\n",
        path.display(),
        bytes
    );
    let body_budget = max_bytes.saturating_sub(header.len());
    let mut budget = body_budget;
    let body = loop {
        let preview = match read_full_output_preview_unbounded(&mut file, &full, budget) {
            Ok(preview) => preview,
            Err(_) => return unreadable(),
        };
        if preview.len() <= body_budget || budget == 0 {
            break preview;
        }
        let next_budget = ((budget as u128 * body_budget as u128) / preview.len() as u128) as usize;
        budget = next_budget.min(budget - 1);
    };
    text_head_tail(&(header + &body), max_bytes)
}

pub(crate) fn model_text_for_inline(text: &str, full_output: &FullOutput) -> String {
    let footer = full_output_marker(full_output);
    let available =
        MODEL_TOOL_OUTPUT_MAX_BYTES.saturating_sub(footer.len() + SECTION_SEPARATOR_BYTES);
    if text.len() <= available {
        return format!("{text}\n\n{footer}");
    }
    let warning = format!(
        "[Tool output transformed and truncated by Gait: transformed value was {} bytes; complete raw output is in the file below]",
        text.len()
    );
    let preview_budget = MODEL_TOOL_OUTPUT_MAX_BYTES
        .saturating_sub(warning.len() + footer.len() + SECTION_SEPARATOR_BYTES * 2);
    let preview = text_head_tail(text, preview_budget);
    format!("{warning}\n\n{preview}\n\n{footer}")
}

pub(crate) fn model_text_for_inline_with_note(
    text: &str,
    note: &str,
    full_output: &FullOutput,
) -> String {
    let footer = full_output_marker(full_output);
    let suffix = format!("\n\n{footer}");
    let body = text.strip_suffix(&suffix).unwrap_or(text);
    model_text_for_inline(&format!("{note}\n{body}"), full_output)
}

pub(crate) fn model_text_for_full_output(
    file: &mut std::fs::File,
    full_output: &FullOutput,
) -> std::io::Result<String> {
    model_text_for_full_output_with_note(file, full_output, None)
}

pub(crate) fn model_text_for_full_output_with_note(
    file: &mut std::fs::File,
    full_output: &FullOutput,
    note: Option<&str>,
) -> std::io::Result<String> {
    let footer = full_output_marker(full_output);
    let warning = format!(
        "[Tool output truncated by Gait: original was {} bytes; showing head and tail]",
        full_output.bytes
    );
    let note = note.unwrap_or("");
    let note_prefix = if note.is_empty() {
        String::new()
    } else {
        format!("{note}\n")
    };
    let small_budget = MODEL_TOOL_OUTPUT_MAX_BYTES
        .saturating_sub(note_prefix.len() + footer.len() + SECTION_SEPARATOR_BYTES);
    if full_output.bytes as usize <= small_budget {
        let body = read_full_output_preview(file, full_output, small_budget)?;
        return Ok(format!("{note_prefix}{body}\n\n{footer}"));
    }

    let preview_budget = MODEL_TOOL_OUTPUT_MAX_BYTES.saturating_sub(
        note_prefix.len() + warning.len() + footer.len() + SECTION_SEPARATOR_BYTES * 2,
    );
    let body = read_full_output_preview(file, full_output, preview_budget)?;
    Ok(format!("{note_prefix}{warning}\n\n{body}\n\n{footer}"))
}

pub(crate) fn model_value_for_full_output(
    mut original: serde_json::Value,
    file: &mut std::fs::File,
    full_output: &FullOutput,
) -> std::io::Result<serde_json::Value> {
    if let serde_json::Value::Object(object) = &mut original {
        if let Some(note) = object.get("output").and_then(serde_json::Value::as_str) {
            let preview = model_text_for_full_output_with_note(file, full_output, Some(note))?;
            object.insert("output".into(), serde_json::Value::String(preview));
            return Ok(original);
        }
    }
    let preview = model_text_for_full_output(file, full_output)?;
    Ok(serde_json::Value::String(preview))
}

pub(crate) fn archive_and_prepare_model_value(
    original: serde_json::Value,
    capture: OutputCapture,
) -> std::io::Result<(serde_json::Value, FullOutput)> {
    let (mut file, full_output) = capture.finish(&original)?;
    let model = model_value_for_full_output(original, &mut file, &full_output)?;
    Ok((model, full_output))
}

/// Spine-side only sibling of `archive_and_prepare_model_value`: instead of
/// the human-facing truncated preview, materializes the FULL archived value
/// (bounded only by `max_bytes`, checked against the archive's real on-disk
/// size via `std::fs::metadata` — never a caller-claimed size) for a Code
/// Mode capability dispatch. JS can't dereference a marker + truncated text
/// the way the transcript renderer can, so it needs the real value back.
///
/// Must only be called from spine/hand-role code, which alone has real disk
/// access — the sealed brain must never call this (see
/// `RelaySynapse::archive_output`'s "keeps the sealed brain free of disk
/// access" invariant). Preserves the exact reconstruction contract the old
/// brain-side `read_archived_or_raw` had: a structured value round-trips
/// through its canonical JSON encoding; anything else comes back as a plain
/// string.
pub(crate) fn archive_and_prepare_full_value(
    original: serde_json::Value,
    capture: OutputCapture,
    max_bytes: usize,
) -> anyhow::Result<serde_json::Value> {
    let (mut file, full_output) = capture.finish(&original)?;
    let real_bytes = full_output.bytes;
    if real_bytes > max_bytes as u64 {
        anyhow::bail!("archived output ({real_bytes} bytes) exceeds the Code Mode output limit ({max_bytes} bytes)");
    }
    file.rewind()?;
    let mut bytes = Vec::new();
    file.take(max_bytes as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        anyhow::bail!(
            "archived output ({} bytes) exceeds the Code Mode output limit ({max_bytes} bytes)",
            bytes.len()
        );
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    Ok(serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text)))
}

pub(crate) fn ensure_archived_model_value(
    original: serde_json::Value,
    gait_dir: &Path,
    session_id: &str,
    tool_name: &str,
) -> std::io::Result<(serde_json::Value, FullOutput)> {
    let text = original
        .get("output")
        .and_then(serde_json::Value::as_str)
        .or_else(|| original.as_str());
    if text.is_some_and(|text| text.len() <= MODEL_TOOL_OUTPUT_MAX_BYTES) {
        if let Some(full_output) = full_output_from_value(&original, gait_dir, session_id) {
            return Ok((original, full_output));
        }
    }
    let path = prepare_tool_output_path(gait_dir, session_id, tool_name)?;
    let capture = OutputCapture::create(path)?;
    archive_and_prepare_model_value(original, capture)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_and_prepare_full_value_round_trips_string_and_structured_values() {
        let dir = tempfile::tempdir().unwrap();
        for original in [
            serde_json::json!("complete output"),
            serde_json::json!({"output":"hi","exit_code":0}),
        ] {
            let path = prepare_tool_output_path(dir.path(), "stest", "probe").unwrap();
            let capture = OutputCapture::create(path).unwrap();
            let full =
                archive_and_prepare_full_value(original.clone(), capture, 1_000_000).unwrap();
            assert_eq!(full, original);
        }
    }

    #[test]
    fn archive_and_prepare_full_value_never_truncates_unlike_the_model_preview() {
        let dir = tempfile::tempdir().unwrap();
        let raw = "line\n".repeat(MODEL_TOOL_OUTPUT_MAX_BYTES);
        let path = prepare_tool_output_path(dir.path(), "stest", "probe").unwrap();
        let capture = OutputCapture::create(path).unwrap();
        let full =
            archive_and_prepare_full_value(serde_json::json!(raw.clone()), capture, 10_000_000)
                .unwrap();
        assert_eq!(full, serde_json::json!(raw));
    }

    #[test]
    fn archive_and_prepare_full_value_enforces_real_file_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = prepare_tool_output_path(dir.path(), "stest", "probe").unwrap();
        let capture = OutputCapture::create(path).unwrap();
        let err = archive_and_prepare_full_value(serde_json::json!("x".repeat(200)), capture, 150)
            .unwrap_err();
        assert!(err
            .to_string()
            .contains("exceeds the Code Mode output limit"));
    }

    #[test]
    fn failure_with_partial_output_includes_short_file_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("partial.txt");
        std::fs::write(&path, "one\ntwo\n").unwrap();
        let what = "[grep error: bad pattern]";
        assert_eq!(
            failure_with_partial_output(what, &path, 400),
            format!(
                "{what}\n[partial output: {} (8 bytes)]\none\ntwo\n",
                path.display()
            )
        );
    }

    #[test]
    fn failure_with_partial_output_bounds_large_and_invalid_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.txt");
        std::fs::write(
            &path,
            "FIRST\n".to_owned() + &"middle\n".repeat(100) + "LAST\n",
        )
        .unwrap();
        let result = failure_with_partial_output("what failed", &path, 400);
        assert!(result.len() <= 400);
        assert!(result.contains("what failed"));
        assert!(result.contains(&path.display().to_string()));
        assert!(result.contains("FIRST"));
        assert!(result.contains("LAST"));
        assert!(result.contains("bytes omitted"));

        let invalid = dir.path().join("invalid.txt");
        std::fs::write(&invalid, vec![0xff; 300]).unwrap();
        assert!(failure_with_partial_output("what failed", &invalid, 400).len() <= 400);
    }

    #[test]
    fn failure_partial_output_keeps_tail_with_invalid_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("invalid-tail.txt");
        let mut bytes = b"FIRST\n".to_vec();
        bytes.extend(std::iter::repeat_n(0xff, 10_000));
        bytes.extend_from_slice(b"\nLAST\n");
        std::fs::write(&path, &bytes).unwrap();

        let result = failure_with_partial_output("what failed", &path, 400);
        assert!(result.len() <= 400);
        assert_eq!(result.matches("bytes omitted").count(), 1);
        let marker_start = result.find("\n... ").unwrap();
        let marker_end = result[marker_start + 1..].find("\n").unwrap() + marker_start + 1;
        let marker = &result[marker_start + 5..marker_end];
        let omitted = marker
            .strip_suffix(" bytes omitted ...")
            .unwrap()
            .parse::<usize>()
            .unwrap();
        let header_end = result.find(" bytes)]\n").unwrap() + " bytes)]\n".len();
        let body = format!(
            "{}{}",
            &result[header_end..marker_start],
            &result[marker_end + 1..]
        );
        let retained = body
            .chars()
            .map(|ch| if ch == '\u{fffd}' { 1 } else { ch.len_utf8() })
            .sum::<usize>();
        assert_eq!(retained + omitted, bytes.len());
        assert!(result.contains("FIRST"));
        assert!(result.contains("bytes omitted"));
        assert!(result.ends_with("\nLAST\n"));
    }

    #[test]
    fn failure_partial_output_keeps_tail_at_multibyte_cut_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("multibyte-tail.txt");
        let text = format!("FIRST\n{}\nLAST\n", "é".repeat(10_000));
        std::fs::write(&path, &text).unwrap();

        for limit in [400, 401, 402, 403] {
            let result = failure_with_partial_output("what failed", &path, limit);
            assert!(result.len() <= limit);
            assert_eq!(result.matches("bytes omitted").count(), 1);
            let marker_start = result.find("\n... ").unwrap();
            let marker_end = result[marker_start + 1..].find("\n").unwrap() + marker_start + 1;
            let marker = &result[marker_start + 5..marker_end];
            let omitted = marker
                .strip_suffix(" bytes omitted ...")
                .unwrap()
                .parse::<usize>()
                .unwrap();
            let header_end = result.find(" bytes)]\n").unwrap() + " bytes)]\n".len();
            let body = format!(
                "{}{}",
                &result[header_end..marker_start],
                &result[marker_end + 1..]
            );
            let retained = body
                .chars()
                .map(|ch| if ch == '\u{fffd}' { 1 } else { ch.len_utf8() })
                .sum::<usize>();
            assert_eq!(omitted + retained, text.len());
            assert!(result.contains("FIRST"));
            assert!(result.contains("bytes omitted"));
            assert!(result.ends_with("\nLAST\n"));
        }
    }

    #[test]
    fn failure_with_partial_output_reports_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.txt");
        let result = failure_with_partial_output("what failed", &path, 400);
        assert!(result.contains("what failed"));
        assert!(result.contains("could not be read"));
    }

    #[cfg(unix)]
    #[test]
    fn failure_with_partial_output_does_not_open_a_fifo_or_follow_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("partial.fifo");
        let fifo_name = fifo.to_string_lossy().into_owned();
        assert_eq!(
            unsafe { libc::mkfifo(std::ffi::CString::new(fifo_name).unwrap().as_ptr(), 0o600) },
            0
        );
        let fifo_for_thread = fifo.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            tx.send(failure_with_partial_output(
                "what failed",
                &fifo_for_thread,
                400,
            ))
            .unwrap();
        });
        let fifo_result = rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        assert!(fifo_result.contains("could not be read"));

        let foreign = dir.path().join("foreign.txt");
        std::fs::write(&foreign, "FOREIGN-CONTENT").unwrap();
        let link = dir.path().join("partial-link");
        std::os::unix::fs::symlink(&foreign, &link).unwrap();
        let link_result = failure_with_partial_output("what failed", &link, 400);
        assert!(link_result.contains("could not be read"));
        assert!(!link_result.contains("FOREIGN-CONTENT"));
    }

    #[test]
    fn structured_full_outputs_have_canonical_key_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("structured.json");
        let value = serde_json::json!({
            "z": { "second": 2, "first": 1 },
            "a": true
        });

        let capture = OutputCapture::create(path.clone()).unwrap();
        archive_and_prepare_model_value(value, capture).unwrap();

        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            r#"{"a":true,"z":{"first":1,"second":2}}"#
        );
    }

    #[test]
    fn full_output_keeps_full_text_while_model_gets_head_tail_and_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.txt");
        let raw = format!(
            "HEAD\n{}\nTAIL",
            "middle".repeat(MODEL_TOOL_OUTPUT_MAX_BYTES)
        );
        let full_output = archive_text(path, &raw).unwrap();
        let mut file = std::fs::File::open(&full_output.path).unwrap();
        let model = model_text_for_full_output(&mut file, &full_output).unwrap();

        assert_eq!(std::fs::read_to_string(&full_output.path).unwrap(), raw);
        assert!(model.contains("HEAD"));
        assert!(model.contains("TAIL"));
        assert!(model.contains("bytes omitted"));
        assert!(model.contains(&full_output.path.display().to_string()));
        assert!(model.len() <= MODEL_TOOL_OUTPUT_MAX_BYTES);
    }

    #[test]
    fn a_growing_file_is_read_only_to_the_recorded_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("growing.txt");

        let small_prefix = "recorded prefix for the small case";
        let small_recorded = small_prefix.len() as u64;
        let small_after = " AFTER-RECORDED-SIZE";
        std::fs::write(&path, format!("{small_prefix}{small_after}")).unwrap();
        let small = FullOutput {
            path: path.clone(),
            bytes: small_recorded,
        };
        let mut file = std::fs::File::open(&path).unwrap();
        let small_model = model_text_for_full_output(&mut file, &small).unwrap();
        assert_eq!(
            small_model,
            format!("{small_prefix}\n\n{}", full_output_marker(&small))
        );
        assert!(!small_model.contains("AFTER-RECORDED-SIZE"));

        let recorded_size = (MODEL_TOOL_OUTPUT_MAX_BYTES * 3) as u64;
        let end = "END-OF-RECORDED";
        let head = "head\n";
        let filler_len = recorded_size as usize - head.len() - end.len();
        let recorded = format!("{head}{}{end}", "x".repeat(filler_len));
        assert_eq!(recorded.len(), recorded_size as usize);
        std::fs::write(&path, format!("{recorded} AFTER-RECORDED-SIZE")).unwrap();
        let large = FullOutput {
            path: path.clone(),
            bytes: recorded_size,
        };
        let mut file = std::fs::File::open(&path).unwrap();
        let large_model = model_text_for_full_output(&mut file, &large).unwrap();
        assert!(large_model.contains("END-OF-RECORDED"));
        assert!(!large_model.contains("AFTER-RECORDED-SIZE"));
    }

    #[cfg(unix)]
    #[test]
    fn a_replaced_reference_is_not_recovered() {
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let root = crate::session::live::outputs_dir(dir.path(), "s-test");
        std::fs::create_dir_all(&root).unwrap();
        let regular_path = root.join("regular.txt");
        let regular_text = "regular output";
        std::fs::write(&regular_path, regular_text).unwrap();
        let regular = FullOutput {
            path: regular_path.clone(),
            bytes: regular_text.len() as u64,
        };
        let marker = full_output_marker(&regular);
        assert_eq!(
            full_output_from_text(&marker, dir.path(), "s-test"),
            Some(regular)
        );

        let symlink_path = root.join("symlink.txt");
        std::os::unix::fs::symlink(&regular_path, &symlink_path).unwrap();
        let symlink_reference = FullOutput {
            path: symlink_path,
            bytes: regular_text.len() as u64,
        };
        assert!(full_output_from_text(
            &full_output_marker(&symlink_reference),
            dir.path(),
            "s-test"
        )
        .is_none());

        let fifo_path = root.join("fifo");
        let fifo_c = std::ffi::CString::new(fifo_path.to_string_lossy().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
        let fifo_reference = FullOutput {
            path: fifo_path,
            bytes: 0,
        };
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let recovered =
                full_output_from_text(&full_output_marker(&fifo_reference), dir.path(), "s-test");
            tx.send(recovered.is_none()).unwrap();
        });
        assert!(rx
            .recv_timeout(Duration::from_secs(10))
            .expect("recovering a FIFO reference blocked"));
    }

    #[test]
    fn sealed_consumer_can_validate_hand_reference_without_reading_full_output() {
        let dir = tempfile::tempdir().unwrap();
        let path = crate::session::live::outputs_dir(dir.path(), "s-test")
            .join("tools/a1b2c3d4/shell.txt");
        let value = serde_json::Value::String(format!(
            "preview\n\n[full output: {} (42 bytes)]",
            path.display()
        ));

        let reference = full_output_ref_from_value(&value, dir.path(), "s-test").unwrap();
        assert_eq!(reference, FullOutput { path, bytes: 42 });
        assert!(full_output_from_value(&value, dir.path(), "s-test").is_none());
    }

    #[test]
    fn full_output_reference_rejects_lexical_escape() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::session::live::outputs_dir(dir.path(), "s-test");
        let escaped = root.join("../s-other/outputs/tools/a1b2c3d4/shell.txt");
        let value =
            serde_json::Value::String(format!("[full output: {} (42 bytes)]", escaped.display()));

        assert!(full_output_ref_from_value(&value, dir.path(), "s-test").is_none());
    }

    #[test]
    fn approval_note_rebounds_inline_preview_without_reading_full_output() {
        let dir = tempfile::tempdir().unwrap();
        let full_output = FullOutput {
            path: crate::session::live::outputs_dir(dir.path(), "s-test")
                .join("tools/a1b2c3d4/shell.txt"),
            bytes: (MODEL_TOOL_OUTPUT_MAX_BYTES * 2) as u64,
        };
        let input = format!(
            "{}\n\n{}",
            "x".repeat(MODEL_TOOL_OUTPUT_MAX_BYTES),
            full_output_marker(&full_output)
        );

        let model = model_text_for_inline_with_note(&input, "[User approved.]", &full_output);
        assert!(model.starts_with("[Tool output transformed and truncated by Gait:"));
        assert!(model.contains("[User approved.]"));
        assert!(model.ends_with(&full_output_marker(&full_output)));
        assert!(model.len() <= MODEL_TOOL_OUTPUT_MAX_BYTES);
    }

    #[cfg(unix)]
    mod unix_capture_tests {
        use super::*;
        use std::sync::mpsc;
        use std::time::Duration;

        fn setup() -> (tempfile::TempDir, PathBuf, PathBuf, OutputCapture) {
            let dir = tempfile::tempdir().unwrap();
            let call = dir.path().join("call");
            std::fs::create_dir(&call).unwrap();
            let path = call.join("shell.txt");
            let foreign = dir.path().join("foreign.txt");
            std::fs::write(&foreign, "FOREIGN-CONTENT").unwrap();
            let capture = OutputCapture::create(path.clone()).unwrap();
            (dir, path, foreign, capture)
        }

        fn refusal<F>(tamper: F)
        where
            F: Fn(&Path, &Path),
        {
            for full in [false, true] {
                let (_dir, path, foreign, capture) = setup();
                tamper(&path, &foreign);
                let result = if full {
                    archive_and_prepare_full_value(serde_json::json!("returned"), capture, 1_000)
                        .map(|_| ())
                } else {
                    archive_and_prepare_model_value(serde_json::json!("returned"), capture)
                        .map(|_| ())
                        .map_err(anyhow::Error::from)
                };
                let error = result.unwrap_err().to_string();
                assert!(
                    !error.contains("FOREIGN-CONTENT"),
                    "error leaked foreign data: {error}"
                );
                assert_eq!(std::fs::read_to_string(foreign).unwrap(), "FOREIGN-CONTENT");
            }
        }

        #[test]
        fn a_symlink_to_another_file_is_refused() {
            refusal(|path, foreign| {
                std::fs::remove_file(path).unwrap();
                std::os::unix::fs::symlink(foreign, path).unwrap();
            });
        }

        #[test]
        fn a_dangling_symlink_is_refused_and_creates_nothing() {
            refusal(|path, _| {
                std::fs::remove_file(path).unwrap();
                std::os::unix::fs::symlink(path.with_extension("missing"), path).unwrap();
            });
            let (_dir, path, _foreign, capture) = setup();
            std::fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink(path.with_extension("missing"), &path).unwrap();
            let _ = archive_and_prepare_model_value(serde_json::json!("x"), capture);
            assert!(!path.with_extension("missing").exists());
        }

        #[test]
        fn a_fifo_is_refused_without_blocking() {
            for full in [false, true] {
                let (_dir, path, foreign, capture) = setup();
                std::fs::remove_file(&path).unwrap();
                assert_eq!(
                    unsafe {
                        libc::mkfifo(
                            std::ffi::CString::new(&*path.to_string_lossy())
                                .unwrap()
                                .as_ptr(),
                            0o600,
                        )
                    },
                    0
                );
                let (tx, rx) = mpsc::channel();
                std::thread::spawn(move || {
                    let result = if full {
                        archive_and_prepare_full_value(serde_json::json!("x"), capture, 100)
                            .map(|_| ())
                    } else {
                        archive_and_prepare_model_value(serde_json::json!("x"), capture)
                            .map(|_| ())
                            .map_err(anyhow::Error::from)
                    };
                    tx.send(result.is_err()).unwrap();
                });
                assert!(rx
                    .recv_timeout(Duration::from_secs(10))
                    .expect("FIFO finalization blocked"));
                assert_eq!(std::fs::read_to_string(foreign).unwrap(), "FOREIGN-CONTENT");
            }
        }

        #[test]
        fn a_directory_is_refused() {
            refusal(|path, _| {
                std::fs::remove_file(path).unwrap();
                std::fs::create_dir(path).unwrap();
            });
        }

        #[test]
        fn another_file_moved_over_the_name_is_refused() {
            for full in [false, true] {
                let (_dir, path, foreign, capture) = setup();
                std::fs::remove_file(&path).unwrap();
                std::fs::rename(&foreign, &path).unwrap();
                let result = if full {
                    archive_and_prepare_full_value(serde_json::json!("x"), capture, 100).map(|_| ())
                } else {
                    archive_and_prepare_model_value(serde_json::json!("x"), capture)
                        .map(|_| ())
                        .map_err(anyhow::Error::from)
                };
                assert!(result.is_err());
                let error = result.unwrap_err().to_string();
                assert!(!error.contains("FOREIGN-CONTENT"));
                assert!(!error.contains("returned"));
                assert_eq!(std::fs::read_to_string(&path).unwrap(), "FOREIGN-CONTENT");
            }
        }

        #[test]
        fn a_hard_link_to_another_file_is_refused() {
            refusal(|path, foreign| {
                std::fs::remove_file(path).unwrap();
                std::fs::hard_link(foreign, path).unwrap();
            });
        }

        #[test]
        fn a_swapped_parent_directory_is_refused() {
            refusal(|path, foreign| {
                let call = path.parent().unwrap().to_path_buf();
                let dir = call.parent().unwrap();
                std::fs::rename(&call, dir.join("old-call")).unwrap();
                let other = dir.join("other");
                std::fs::create_dir(&other).unwrap();
                std::fs::write(other.join("shell.txt"), "FOREIGN-CONTENT").unwrap();
                std::os::unix::fs::symlink(&other, &call).unwrap();
                let _ = foreign;
            });
        }

        #[test]
        fn a_deleted_name_is_refused() {
            for full in [false, true] {
                let (_dir, path, foreign, capture) = setup();
                std::fs::remove_file(&path).unwrap();
                let result = if full {
                    archive_and_prepare_full_value(serde_json::json!("x"), capture, 100).map(|_| ())
                } else {
                    archive_and_prepare_model_value(serde_json::json!("x"), capture)
                        .map(|_| ())
                        .map_err(anyhow::Error::from)
                };
                assert!(result.is_err());
                assert!(!path.exists());
                assert_eq!(std::fs::read_to_string(foreign).unwrap(), "FOREIGN-CONTENT");
            }
        }

        #[test]
        fn an_untouched_capture_holds_the_returned_value() {
            for full in [false, true] {
                let (_dir, path, _foreign, capture) = setup();
                let original = if full {
                    serde_json::json!({"b": 2, "a": 1})
                } else {
                    serde_json::json!("hello")
                };
                if full {
                    archive_and_prepare_full_value(original, capture, 100).unwrap();
                } else {
                    archive_and_prepare_model_value(original, capture).unwrap();
                }
                let text = std::fs::read_to_string(path).unwrap();
                assert!(text == "hello" || text == r#"{"a":1,"b":2}"#);
            }
        }

        #[test]
        fn an_empty_tool_output_stays_empty() {
            let (_dir, path, _foreign, capture) = setup();
            std::fs::File::create(&path).unwrap();
            archive_and_prepare_model_value(serde_json::json!("returned"), capture).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), b"");
        }

        #[test]
        fn an_unfinished_capture_leaves_no_marker() {
            let (_dir, path, _foreign, capture) = setup();
            drop(capture);
            assert!(std::fs::read(&path).unwrap().is_empty());
        }

        #[test]
        fn large_output_written_by_the_hand_reads_in_full() {
            let (_dir, path, _foreign, capture) = setup();
            let raw = (0..400_000)
                .map(|n| format!("line-{n}\n"))
                .collect::<String>();
            std::fs::write(&path, &raw).unwrap();
            let (model, full) =
                archive_and_prepare_model_value(serde_json::json!("ignored"), capture).unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
            let model = model.as_str().unwrap();
            assert!(model.contains("line-0"));
            assert!(model.contains("line-399999"));
            assert_eq!(full.bytes, raw.len() as u64);
        }

        #[test]
        fn dropping_after_hand_write_leaves_hand_content() {
            let (_dir, path, _foreign, capture) = setup();
            std::fs::write(&path, "hand content").unwrap();
            drop(capture);
            assert_eq!(std::fs::read_to_string(path).unwrap(), "hand content");
        }
    }
}
