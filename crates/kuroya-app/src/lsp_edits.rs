use crate::lsp_text_positions::{
    lsp_line_content_utf16_len, lsp_one_based_utf16_position_to_buffer_char,
};
use kuroya_core::{LspDocumentHighlight, LspTextEdit, TextBuffer, TextEdit as BufferTextEdit};
use std::{ops::Range, path::Path};

mod completion;

pub(crate) use completion::{
    CompletionBufferEditPlan, apply_completion_passthrough_events_with_editor_keys,
    completion_buffer_edit_plan,
};

#[cfg(test)]
pub(crate) use completion::{
    apply_completion_passthrough_events, completion_buffer_edits,
    completion_passthrough_edit_intent, completion_passthrough_edit_intent_with_acceptance,
};

pub(crate) fn buffer_text_edits_from_lsp(
    buffer: &TextBuffer,
    edits: &[LspTextEdit],
) -> Option<Vec<BufferTextEdit>> {
    match edits {
        [] => return Some(Vec::new()),
        [edit] => {
            let range = lsp_text_edit_to_buffer_range(buffer, edit)?;
            return Some(vec![BufferTextEdit {
                range,
                inserted: buffer.with_buffer_line_endings(&edit.new_text).into_owned(),
            }]);
        }
        _ => {}
    }

    let mut buffer_edits = Vec::with_capacity(edits.len());
    for edit in edits {
        buffer_edits.push(BufferTextEdit {
            range: lsp_text_edit_to_buffer_range(buffer, edit)?,
            inserted: buffer.with_buffer_line_endings(&edit.new_text).into_owned(),
        });
    }
    if !sort_buffer_edits_by_range_and_reject_overlaps(&mut buffer_edits) {
        return None;
    }
    Some(buffer_edits)
}

fn lsp_text_edit_to_buffer_range(buffer: &TextBuffer, edit: &LspTextEdit) -> Option<Range<usize>> {
    let start =
        lsp_one_based_utf16_position_to_buffer_char(buffer, edit.start_line, edit.start_column)?;
    let end = lsp_text_edit_end_to_buffer_char(buffer, edit)?;
    (start <= end).then_some(start..end)
}

/// Servers that replace a whole line or file often send an end past the text,
/// which means the end of that line or file.
fn lsp_text_edit_end_to_buffer_char(buffer: &TextBuffer, edit: &LspTextEdit) -> Option<usize> {
    let line = edit.end_line.checked_sub(1)?;
    let utf16_column = edit.end_column.checked_sub(1)?;
    if line >= buffer.len_lines() {
        return Some(buffer.len_chars());
    }
    if utf16_column > lsp_line_content_utf16_len(buffer, line)? {
        return Some(buffer.line_content_end_char(line));
    }
    lsp_one_based_utf16_position_to_buffer_char(buffer, edit.end_line, edit.end_column)
}

fn sort_buffer_edits_by_range_and_reject_overlaps(edits: &mut [BufferTextEdit]) -> bool {
    if edits.len() <= 1 {
        return true;
    }

    edits.sort_by(|left, right| {
        left.range
            .start
            .cmp(&right.range.start)
            .then(left.range.end.cmp(&right.range.end))
    });

    edits
        .windows(2)
        .all(|pair| pair[0].range.end <= pair[1].range.start)
}

pub(crate) fn document_highlight_char_range(
    buffer: &TextBuffer,
    highlight: &LspDocumentHighlight,
) -> Option<Range<usize>> {
    let start =
        lsp_one_based_utf16_position_to_buffer_char(buffer, highlight.line, highlight.column)?;
    let end = lsp_one_based_utf16_position_to_buffer_char(
        buffer,
        highlight.end_line,
        highlight.end_column,
    )?;
    (start < end).then_some(start..end)
}

pub(crate) fn apply_lsp_edits_to_text(
    path: &Path,
    text: String,
    edits: &[LspTextEdit],
) -> Option<String> {
    let mut buffer = TextBuffer::from_text(0, Some(path.to_path_buf()), text);
    let buffer_edits = buffer_text_edits_from_lsp(&buffer, edits)?;
    buffer.apply_edits(buffer_edits);
    Some(buffer.text())
}

#[cfg(test)]
mod tests {
    use super::buffer_text_edits_from_lsp;
    use kuroya_core::{LspTextEdit, TextBuffer};

    #[test]
    fn lsp_edits_are_sorted_in_place_and_reject_overlaps() {
        let buffer = TextBuffer::from_text(1, None, "abc\ndef\n".to_owned());
        let edits = vec![
            LspTextEdit {
                path: "src/lib.rs".into(),
                start_line: 2,
                start_column: 1,
                end_line: 2,
                end_column: 1,
                new_text: "X".to_owned(),
            },
            LspTextEdit {
                path: "src/lib.rs".into(),
                start_line: 1,
                start_column: 1,
                end_line: 1,
                end_column: 1,
                new_text: "Y".to_owned(),
            },
        ];

        let buffer_edits = buffer_text_edits_from_lsp(&buffer, &edits).unwrap();

        assert_eq!(buffer_edits[0].range, 0..0);
        assert_eq!(buffer_edits[1].range, 4..4);

        let overlapping = vec![
            LspTextEdit {
                path: "src/lib.rs".into(),
                start_line: 1,
                start_column: 2,
                end_line: 1,
                end_column: 4,
                new_text: "left".to_owned(),
            },
            LspTextEdit {
                path: "src/lib.rs".into(),
                start_line: 1,
                start_column: 1,
                end_line: 1,
                end_column: 3,
                new_text: "right".to_owned(),
            },
        ];

        assert!(buffer_text_edits_from_lsp(&buffer, &overlapping).is_none());
    }

    #[test]
    fn lsp_edits_use_the_line_endings_of_the_file() {
        let edit = LspTextEdit {
            path: "src/lib.rs".into(),
            start_line: 1,
            start_column: 1,
            end_line: 1,
            end_column: 1,
            new_text: "use a;\nuse b;\n".to_owned(),
        };
        let edited = super::apply_lsp_edits_to_text(
            "src/lib.rs".as_ref(),
            "fn a() {}\r\nfn b() {}\r\n".to_owned(),
            &[edit],
        )
        .unwrap();

        assert_eq!(edited, "use a;\r\nuse b;\r\nfn a() {}\r\nfn b() {}\r\n");
    }

    #[test]
    fn lsp_edits_that_end_past_the_text_stop_at_the_end_of_it() {
        let edited = |end_line, end_column| {
            let edit = LspTextEdit {
                path: "main.py".into(),
                start_line: 1,
                start_column: 1,
                end_line,
                end_column,
                new_text: "a = 1".to_owned(),
            };
            super::apply_lsp_edits_to_text("main.py".as_ref(), "a=1\nb=2".to_owned(), &[edit])
        };

        assert_eq!(edited(3, 1).as_deref(), Some("a = 1"));
        assert_eq!(edited(1, 1000).as_deref(), Some("a = 1\nb=2"));
    }
}
