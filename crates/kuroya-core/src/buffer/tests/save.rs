use super::*;

#[test]
fn trim_final_newlines_strips_mixed_line_endings_and_reappends_preferred_once() {
    assert_eq!(
        clean_text_for_save("a\nb\r\n\r\n", false, false, true),
        "a\nb\r\n"
    );
    assert_eq!(
        clean_text_for_save("a\r\nb\n\n", false, false, true),
        "a\r\nb\n"
    );
    assert_eq!(clean_text_for_save("\n\r\n", false, false, true), "\n");
}

#[test]
fn buffer_save_cleanup_trims_mixed_final_newlines() {
    let mut buffer = TextBuffer::from_text(1, None, "a\r\nb\n\n\r\n".to_owned());

    assert!(buffer.apply_save_cleanup(false, false, true));
    assert_eq!(buffer.text(), "a\r\nb\r\n");
}

#[test]
fn preferred_line_ending_majority_vote() {
    let lf_majority = TextBuffer::from_text(1, None, "a\nb\nc\r\n".to_owned());
    assert_eq!(lf_majority.preferred_line_ending(), "\n");

    let crlf_majority = TextBuffer::from_text(2, None, "a\r\nb\r\nc\n".to_owned());
    assert_eq!(crlf_majority.preferred_line_ending(), "\r\n");
}

#[test]
fn preferred_line_ending_tie_breaks_with_first_line_ending() {
    let crlf_first = TextBuffer::from_text(3, None, "a\r\nb\n".to_owned());
    assert_eq!(crlf_first.preferred_line_ending(), "\r\n");

    let lf_first = TextBuffer::from_text(4, None, "a\nb\r\n".to_owned());
    assert_eq!(lf_first.preferred_line_ending(), "\n");

    assert_eq!(
        clean_text_for_save("a\r\nb\nc", false, true, false),
        "a\r\nb\nc\r\n"
    );
    assert_eq!(
        clean_text_for_save("a\nb\r\nc", false, true, false),
        "a\nb\r\nc\n"
    );
}

#[test]
fn preferred_line_ending_defaults_to_lf_for_empty_or_newline_free_buffers() {
    let empty = TextBuffer::from_text(5, None, String::new());
    assert_eq!(empty.preferred_line_ending(), "\n");

    let single_line = TextBuffer::from_text(6, None, "single".to_owned());
    assert_eq!(single_line.preferred_line_ending(), "\n");
}

#[test]
fn lone_trailing_cr_counts_as_final_newline_on_save() {
    assert_eq!(
        clean_text_for_save("hello\r", false, true, false),
        "hello\r"
    );
    assert_eq!(clean_text_for_save("hello\r", false, true, true), "hello\r");

    let mut buffer = TextBuffer::from_text(7, None, "hello\r".to_owned());
    assert!(!buffer.apply_save_cleanup(false, true, false));
    assert_eq!(buffer.text(), "hello\r");
}

#[test]
fn inserted_text_keeps_the_line_endings_of_the_buffer() {
    let mut crlf = TextBuffer::from_text(1, None, "a\r\nb\r\n".to_owned());
    crlf.set_single_cursor(0);
    crlf.insert_at_cursors("one\ntwo\r\n");
    assert_eq!(crlf.text(), "one\r\ntwo\r\na\r\nb\r\n");
    assert_eq!(crlf.cursor_position().line, 2);
    assert!(crlf.insert_texts_at_cursors(vec!["x\ny".to_owned()]));
    assert_eq!(crlf.text(), "one\r\ntwo\r\nx\r\nya\r\nb\r\n");
    assert_eq!(crlf.cursor_position().line, 3);
    assert_eq!(crlf.cursor_position().column, 1);
    assert!(crlf.undo());
    assert!(crlf.undo());
    assert_eq!(crlf.text(), "a\r\nb\r\n");

    let mut lf = TextBuffer::from_text(1, None, "a\nb\n".to_owned());
    lf.set_single_cursor(0);
    lf.insert_at_cursors("one\r\ntwo\n");
    assert_eq!(lf.text(), "one\ntwo\na\nb\n");

    let mut single_line = TextBuffer::from_text(1, None, "a".to_owned());
    single_line.set_single_cursor(0);
    single_line.insert_at_cursors("one\r\ntwo");
    assert_eq!(single_line.text(), "one\r\ntwoa");
}

#[test]
fn save_cleanup_keeps_the_cursor_in_place() {
    let mut buffer = TextBuffer::from_text(1, None, "one  \ntwo\n".to_owned());
    buffer.set_single_cursor(1);

    assert!(buffer.apply_save_cleanup(true, true, true));
    assert_eq!(buffer.text(), "one\ntwo\n");
    assert_eq!(buffer.cursor_position().line, 0);
    assert_eq!(buffer.cursor_position().column, 1);
    assert!(buffer.undo());
    assert_eq!(buffer.text(), "one  \ntwo\n");
    assert_eq!(buffer.cursor_position().column, 1);
}
