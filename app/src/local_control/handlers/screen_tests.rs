use ::local_control::{ActionAccess, ActionKind};

use super::{encode_pty_input, snapshot_terminal};
use crate::terminal::model::TerminalModel;

#[test]
fn send_keys_turns_a_newline_into_enter_without_doubling_submit() {
    let bytes = encode_pty_input("echo hi\n", true, &[]).expect("newline encodes");
    assert_eq!(bytes, b"echo hi\r");
}

#[test]
fn send_keys_appends_enter_when_submit_is_set() {
    let bytes = encode_pty_input("echo hi", true, &[]).expect("submit encodes");
    assert_eq!(bytes, b"echo hi\r");
}

#[test]
fn send_keys_writes_ctrl_c_after_text() {
    let bytes = encode_pty_input("partial", false, &["ctrl-c".to_owned()]).expect("ctrl-c encodes");
    assert_eq!(bytes, b"partial\x03");
}

#[test]
fn send_keys_rejects_an_empty_request_and_an_unknown_key() {
    let empty = encode_pty_input("", false, &[]).expect_err("empty input");
    assert_eq!(empty.code, ::local_control::ErrorCode::InvalidParams);

    let unknown = encode_pty_input("", false, &["f1".to_owned()]).expect_err("unknown key");
    assert_eq!(unknown.code, ::local_control::ErrorCode::InvalidParams);
}

#[test]
fn read_screen_returns_alternate_screen_text_and_cursor() {
    let mut model = TerminalModel::mock(None, None);
    model.enter_alt_screen(true);
    model.process_bytes("hello");

    let snapshot = snapshot_terminal(&model, 0);

    assert!(snapshot.alt_screen);
    assert!(
        snapshot.text.contains("hello"),
        "visible grid was {:?}",
        snapshot.text
    );
    assert_eq!(snapshot.cursor_column, 5);
    assert_eq!(snapshot.cursor_row, 0);
}

#[test]
fn read_screen_includes_earlier_blocks_when_scrollback_is_requested() {
    let mut model = TerminalModel::mock(None, None);
    model.simulate_block("echo one", "one\n");
    model.simulate_block("echo two", "two\n");

    let snapshot = snapshot_terminal(&model, 40);

    assert!(!snapshot.alt_screen);
    assert!(
        snapshot.text.contains("one"),
        "scrollback was {:?}",
        snapshot.text
    );
    assert!(snapshot.scrollback_lines > 0);
}

#[test]
fn pane_read_screen_is_marked_read_and_send_keys_is_marked_write() {
    assert_eq!(ActionKind::PaneReadScreen.access(), ActionAccess::Read);
    assert_eq!(
        ActionKind::PaneReadScreen.metadata().result_spec,
        ::local_control::protocol::ActionResultSpec::ScreenText
    );
    assert_eq!(ActionKind::InputSendKeys.access(), ActionAccess::Write);
    assert_eq!(ActionKind::InputInsert.access(), ActionAccess::Write);
}
