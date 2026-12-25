//! Read a pane's visible terminal grid and encode bytes for its PTY.
#[cfg(test)]
#[path = "screen_tests.rs"]
mod tests;

use ::local_control::protocol::{ScreenReadParams, SendKeysParams, TargetSelector};
use ::local_control::{ActionKind, ControlError, ErrorCode, InstanceId};
use serde_json::json;
use warpui::ModelContext;

use crate::local_control::LocalControlBridge;
use crate::local_control::resolver::{decode_params, input_target_pane_id, target_pane_group};
use crate::terminal::model::grid::grid_handler::GridHandler;
use crate::terminal::model::grid::{Dimensions, RespectDisplayedOutput};
use crate::terminal::model::index::Point;
use crate::terminal::model::{RespectObfuscatedSecrets, TerminalModel};

const MAX_SCROLLBACK_LINES: u32 = 5_000;
const MAX_PTY_BYTES: usize = 64 * 1024;
const MAX_EARLIER_BLOCKS: usize = 64;

pub(super) struct ScreenSnapshot {
    pub alt_screen: bool,
    pub columns: u32,
    pub rows: u32,
    pub scrollback_lines: u32,
    pub cursor_row: u32,
    pub cursor_column: u32,
    pub text: String,
}

pub(crate) fn pane_read_screen(
    params: &serde_json::Value,
    target: &TargetSelector,
    ctx: &mut ModelContext<LocalControlBridge>,
) -> Result<serde_json::Value, ControlError> {
    let params = decode_params::<ScreenReadParams>(params)?;
    if params.scrollback_lines > MAX_SCROLLBACK_LINES {
        return Err(ControlError::new(
            ErrorCode::InvalidParams,
            format!("pane.read_screen accepts at most {MAX_SCROLLBACK_LINES} scrollback lines"),
        ));
    }
    let pane_group = target_pane_group(ActionKind::PaneReadScreen, target, ctx)?;
    let pane_id = input_target_pane_id(ActionKind::PaneReadScreen, target, &pane_group, ctx)?;
    let terminal_view = pane_group
        .read(ctx, |pane_group, ctx| {
            pane_group.terminal_view_from_pane_id(pane_id, ctx)
        })
        .ok_or_else(|| {
            ControlError::new(
                ErrorCode::MissingTarget,
                "pane.read_screen requires a terminal pane",
            )
        })?;
    let input_text = terminal_view.read(ctx, |terminal_view, ctx| {
        terminal_view.input().as_ref(ctx).buffer_text(ctx)
    });
    let snapshot = terminal_view.read(ctx, |terminal_view, _ctx| {
        snapshot_terminal(&terminal_view.model.lock(), params.scrollback_lines)
    });
    let input_text = if snapshot.alt_screen {
        None
    } else {
        Some(input_text)
    };
    Ok(json!({
        "action": ActionKind::PaneReadScreen.as_str(),
        "pane_id": pane_id.to_string(),
        "alt_screen": snapshot.alt_screen,
        "columns": snapshot.columns,
        "rows": snapshot.rows,
        "scrollback_lines": snapshot.scrollback_lines,
        "cursor": {
            "row": snapshot.cursor_row,
            "column": snapshot.cursor_column,
        },
        "text": snapshot.text,
        "input_text": input_text,
    }))
}

pub(super) fn encode_pty_input(
    text: &str,
    submit: bool,
    keys: &[String],
) -> Result<Vec<u8>, ControlError> {
    let mut bytes = Vec::new();
    push_terminal_text(&mut bytes, text);
    for key in keys {
        bytes.extend(control_key_bytes(key)?);
    }
    if submit && !bytes.ends_with(b"\r") {
        bytes.push(b'\r');
    }
    if bytes.is_empty() {
        return Err(ControlError::new(
            ErrorCode::InvalidParams,
            "input.send_keys requires text, submit, or a key",
        ));
    }
    if bytes.len() > MAX_PTY_BYTES {
        return Err(ControlError::new(
            ErrorCode::InvalidParams,
            format!("input.send_keys accepts at most {MAX_PTY_BYTES} bytes"),
        ));
    }
    Ok(bytes)
}

pub(crate) fn input_send_keys(
    instance_id: &Option<InstanceId>,
    params: &serde_json::Value,
    target: &TargetSelector,
    ctx: &mut ModelContext<LocalControlBridge>,
) -> Result<serde_json::Value, ControlError> {
    let params = decode_params::<SendKeysParams>(params)?;
    let bytes = encode_pty_input(&params.text, params.submit, &params.keys)?;
    let pane_group = target_pane_group(ActionKind::InputSendKeys, target, ctx)?;
    let pane_id = input_target_pane_id(ActionKind::InputSendKeys, target, &pane_group, ctx)?;
    let terminal_view = pane_group
        .read(ctx, |pane_group, ctx| {
            pane_group.terminal_view_from_pane_id(pane_id, ctx)
        })
        .ok_or_else(|| {
            ControlError::new(
                ErrorCode::MissingTarget,
                "input.send_keys requires a terminal pane",
            )
        })?;
    let byte_count = bytes.len();
    let forwarded = terminal_view.update(ctx, |terminal_view, ctx| {
        terminal_view.write_user_bytes_to_pty(bytes, ctx)
    });
    if !forwarded {
        return Err(ControlError::new(
            ErrorCode::TargetStateConflict,
            "input.send_keys cannot write while an agent controls the active command",
        ));
    }
    Ok(json!({
        "action": ActionKind::InputSendKeys.as_str(),
        "ok": true,
        "instance_id": instance_id.as_ref().map(|id| id.0.as_str()),
        "pane_id": pane_id.to_string(),
        "byte_count": byte_count,
    }))
}

pub(super) fn snapshot_terminal(model: &TerminalModel, scrollback_lines: u32) -> ScreenSnapshot {
    let alt_screen = model.is_alt_screen_active();
    let mut snapshot = snapshot_grid(model.active_grid_handler(), scrollback_lines);
    snapshot.alt_screen = alt_screen;
    if alt_screen {
        return snapshot;
    }
    let extra = scrollback_lines.saturating_sub(snapshot.scrollback_lines) as usize;
    if extra == 0 {
        return snapshot;
    }
    let prefix = earlier_block_lines(model, extra);
    if prefix.is_empty() {
        return snapshot;
    }
    snapshot.scrollback_lines += prefix.len() as u32;
    let (text, row, column) = combine_scrollback(
        &prefix,
        &snapshot.text,
        snapshot.cursor_row,
        snapshot.cursor_column,
    );
    snapshot.text = text;
    snapshot.cursor_row = row;
    snapshot.cursor_column = column;
    snapshot
}

fn snapshot_grid(grid: &GridHandler, scrollback_lines: u32) -> ScreenSnapshot {
    let columns = grid.columns();
    let visible = grid.visible_rows();
    let history = grid.history_size();
    let total = grid.total_rows();
    if columns == 0 || total == 0 {
        return ScreenSnapshot {
            alt_screen: false,
            columns: columns as u32,
            rows: visible as u32,
            scrollback_lines: 0,
            cursor_row: 0,
            cursor_column: 0,
            text: String::new(),
        };
    }
    let start = history.saturating_sub(scrollback_lines as usize);
    let end = history
        .saturating_add(visible)
        .saturating_sub(1)
        .min(total - 1);
    let start = start.min(end);
    let text = grid.bounds_to_string(
        Point::new(start, 0),
        Point::new(end, columns - 1),
        false,
        RespectObfuscatedSecrets::Yes,
        false,
        RespectDisplayedOutput::No,
    );
    let cursor = grid.cursor_point();
    let max_row = end - start;
    ScreenSnapshot {
        alt_screen: false,
        columns: columns as u32,
        rows: visible as u32,
        scrollback_lines: history.saturating_sub(start) as u32,
        cursor_row: cursor.row.saturating_sub(start).min(max_row) as u32,
        cursor_column: cursor.col.min(columns - 1) as u32,
        text,
    }
}

fn earlier_block_lines(model: &TerminalModel, limit: usize) -> Vec<String> {
    if limit == 0 {
        return Vec::new();
    }
    let blocks = model.block_list().blocks();
    if blocks.len() <= 1 {
        return Vec::new();
    }
    let mut lines = Vec::new();
    for block in blocks[..blocks.len() - 1]
        .iter()
        .rev()
        .take(MAX_EARLIER_BLOCKS)
    {
        let mut block_lines = block
            .command_and_output_to_string()
            .lines()
            .map(ToOwned::to_owned)
            .collect::<Vec<_>>();
        block_lines.append(&mut lines);
        lines = block_lines;
        if lines.len() >= limit {
            break;
        }
    }
    if lines.len() > limit {
        let start = lines.len() - limit;
        lines.drain(..start);
    }
    lines
}

fn combine_scrollback(
    prefix: &[String],
    grid_text: &str,
    cursor_row: u32,
    cursor_column: u32,
) -> (String, u32, u32) {
    let prefix_text = prefix.join("\n");
    if grid_text.is_empty() {
        let row = prefix_text.lines().count().saturating_sub(1) as u32;
        return (prefix_text, row, 0);
    }
    let text = format!("{prefix_text}\n{grid_text}");
    let shifted = cursor_row.saturating_add(prefix.len() as u32);
    let last = text.lines().count().saturating_sub(1) as u32;
    (text, shifted.min(last), cursor_column)
}

fn push_terminal_text(out: &mut Vec<u8>, text: &str) {
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push(b'\r');
            }
            '\n' => out.push(b'\r'),
            _ => {
                let mut buf = [0u8; 4];
                out.extend_from_slice(character.encode_utf8(&mut buf).as_bytes());
            }
        }
    }
}

fn control_key_bytes(key: &str) -> Result<Vec<u8>, ControlError> {
    let bytes: &[u8] = match key {
        "enter" | "return" => b"\r",
        "tab" => b"\t",
        "escape" | "esc" => b"\x1b",
        "backspace" => b"\x7f",
        "ctrl-c" => b"\x03",
        "ctrl-d" => b"\x04",
        "ctrl-z" => b"\x1a",
        _ => {
            return Err(ControlError::new(
                ErrorCode::InvalidParams,
                format!("input.send_keys does not accept key {key:?}"),
            ));
        }
    };
    Ok(bytes.to_vec())
}
