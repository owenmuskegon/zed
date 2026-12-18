use crate::{
    Anchor, Autoscroll, Editor, FormatJson, HighlightKey, MBTextSummary, MinifyJson,
    MultiBufferOffset, MultiBufferSnapshot, Point, Selection, SelectionGoal, ToPoint,
};
use gpui::{App, Context, HighlightStyle, PromptLevel, Task, UnderlineStyle, Window, px};
use serde_json::value::RawValue;
use std::{ops::Range, time::Duration};
use theme::ActiveTheme;
use util::{
    ResultExt,
    json::{JsonFormat, format_json},
};
use workspace::{Toast, notifications::NotificationId};

pub(super) struct JsonErrorHighlights {
    pub(super) edit_count: usize,
    _clear_task: Task<()>,
}

struct JsonError {
    error: serde_json::Error,
    position: Anchor,
    highlight: Range<Anchor>,
}

impl Editor {
    pub(super) fn supports_json_transforms(&self, cx: &App) -> bool {
        self.mode.is_full() && self.buffer.read(cx).is_singleton() && !self.read_only(cx)
    }

    pub(super) fn format_json(
        &mut self,
        _: &FormatJson,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.transform_json(true, window, cx);
    }

    pub(super) fn minify_json(
        &mut self,
        _: &MinifyJson,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.transform_json(false, window, cx);
    }

    fn transform_json(&mut self, pretty: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.supports_json_transforms(cx) {
            return;
        }
        self.clear_json_errors(cx);
        let snapshot = self.display_snapshot(cx);
        let buffer = snapshot.buffer_snapshot();
        let selections = self.selections.all_adjusted(&snapshot);
        let mut ranges = selections
            .iter()
            .filter(|selection| !selection.is_empty())
            .map(|selection| {
                buffer.point_to_offset(selection.start)..buffer.point_to_offset(selection.end)
            })
            .collect::<Vec<_>>();
        let whole_buffer = ranges.is_empty();
        if whole_buffer {
            ranges.push(MultiBufferOffset(0)..buffer.len());
        }

        let mut edits = Vec::new();
        let mut errors = Vec::new();
        let mut cursors = None;
        for range in ranges {
            let source = buffer.text_for_range(range.clone()).collect::<String>();
            let value = match serde_json::from_str::<&RawValue>(&source) {
                Ok(value) => value,
                Err(error) => {
                    errors.push(JsonError::new(error, &source, range.start, buffer));
                    continue;
                }
            };
            let output = if pretty {
                pretty_json(value, &source, range.start, buffer, cx)
            } else {
                format_json(value, JsonFormat::Compact)
            };
            if output != source {
                if whole_buffer {
                    let mut mapped = self.selections.all::<MultiBufferOffset>(&snapshot);
                    remap_cursors(&source, &output, &mut mapped);
                    cursors = Some(mapped);
                }
                edits.push((range, output));
            }
        }

        if !edits.is_empty() {
            self.finalize_last_transaction(cx);
            self.transact(window, cx, |editor, window, cx| {
                editor
                    .buffer
                    .update(cx, |buffer, cx| buffer.edit(edits, None, cx));
                editor.change_selections(Default::default(), window, cx, |updated| {
                    if let Some(cursors) = cursors {
                        updated.select(cursors);
                    } else {
                        updated.select(
                            selections
                                .into_iter()
                                .map(|selection| Selection {
                                    start: buffer.anchor_before(selection.start),
                                    end: buffer.anchor_after(selection.end),
                                    id: selection.id,
                                    reversed: selection.reversed,
                                    goal: SelectionGoal::None,
                                })
                                .collect(),
                        );
                    }
                });
            });
            self.finalize_last_transaction(cx);
        }
        self.show_json_errors(errors, window, cx);
    }

    fn show_json_errors(
        &mut self,
        errors: Vec<JsonError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(first) = errors.first() else {
            return;
        };
        let buffer = self.buffer.read(cx).snapshot(cx);
        let message = first.message(&buffer, errors.len());
        let position = first.position;
        let highlights = errors.into_iter().map(|error| error.highlight).collect();
        self.unfold_ranges(&[position..position], false, false, cx);
        self.request_autoscroll(Autoscroll::fit().for_anchor(position), cx);
        if buffer.is_empty() {
            self.highlight_rows::<JsonError>(
                Anchor::Min..Anchor::Max,
                |cx| cx.theme().status().error_background,
                Default::default(),
                cx,
            );
        }
        self.highlight_text(
            HighlightKey::JsonError,
            highlights,
            HighlightStyle {
                underline: Some(UnderlineStyle {
                    thickness: px(1.),
                    color: Some(cx.theme().status().error),
                    wavy: true,
                }),
                ..Default::default()
            },
            cx,
        );
        if let Some(workspace) = self.workspace() {
            workspace.update(cx, |workspace, cx| {
                workspace.show_toast(
                    Toast::new(NotificationId::unique::<JsonError>(), message).autohide(),
                    cx,
                );
            });
        } else {
            let prompt = window.prompt(PromptLevel::Warning, &message, None, &["OK"], cx);
            cx.spawn(async move |_, _| {
                prompt.await.log_err();
            })
            .detach();
        }
        self.json_error_highlights = Some(JsonErrorHighlights {
            edit_count: buffer.edit_count(),
            _clear_task: cx.spawn(async move |editor, cx| {
                cx.background_executor().timer(Duration::from_secs(5)).await;
                editor
                    .update(cx, |editor, cx| editor.clear_json_errors(cx))
                    .log_err();
            }),
        });
    }

    pub(super) fn clear_json_errors(&mut self, cx: &mut Context<Self>) {
        if self.json_error_highlights.take().is_some() {
            self.clear_row_highlights::<JsonError>();
            self.clear_highlights(HighlightKey::JsonError, cx);
        }
    }
}

// Replacing the whole document would otherwise collapse every cursor onto the same
// boundary. Non-whitespace bytes correspond exactly, even inside escaped strings.
fn remap_cursors(source: &str, output: &str, cursors: &mut [Selection<MultiBufferOffset>]) {
    fn offsets(text: &str) -> impl Iterator<Item = usize> + '_ {
        text.bytes()
            .enumerate()
            .filter_map(|(offset, byte)| (!byte.is_ascii_whitespace()).then_some(offset))
            .chain(std::iter::once(text.len()))
    }

    let mut cursors = cursors.iter_mut().peekable();
    let mut previous_end = 0;
    for (before, after) in offsets(source).zip(offsets(output)) {
        while let Some(cursor) = cursors.next_if(|cursor| cursor.start.0 <= before) {
            let offset = after
                .saturating_sub(before - cursor.start.0)
                .max(previous_end);
            cursor.collapse_to(MultiBufferOffset(offset), SelectionGoal::None);
        }
        if cursors.peek().is_none() {
            break;
        }
        previous_end = after + 1;
    }
}

fn pretty_json(
    value: &RawValue,
    source: &str,
    start: MultiBufferOffset,
    buffer: &MultiBufferSnapshot,
    cx: &App,
) -> String {
    let point = buffer.offset_to_point(start);
    let settings = buffer.language_settings_at(start, cx);
    let indent = if settings.hard_tabs {
        "\t".to_owned()
    } else {
        " ".repeat(settings.tab_size.get() as usize)
    };
    let mut prefix = buffer
        .text_for_range(Point::new(point.row, 0)..point)
        .flat_map(str::chars)
        .take_while(|character| matches!(character, ' ' | '\t'))
        .collect::<String>();
    let selected_indent = if source.len() < buffer.len().0 && prefix.len() == point.column as usize
    {
        source
            .chars()
            .take_while(|character| matches!(character, ' ' | '\t'))
            .collect::<String>()
    } else {
        String::new()
    };
    prefix.push_str(&selected_indent);
    let mut output = format_json(
        value,
        JsonFormat::Pretty {
            indent: &indent,
            prefix: &prefix,
        },
    );
    if !selected_indent.is_empty() {
        output.insert_str(0, &selected_indent);
    }
    if source.ends_with('\n') {
        output.push('\n');
    }
    output
}

impl JsonError {
    fn new(
        error: serde_json::Error,
        source: &str,
        start: MultiBufferOffset,
        buffer: &MultiBufferSnapshot,
    ) -> Self {
        // serde_json reports one-based byte columns relative to the parsed selection.
        let offset = if error.is_eof() {
            source.len()
        } else {
            let line_start = source
                .split_inclusive('\n')
                .take(error.line().saturating_sub(1))
                .map(str::len)
                .sum::<usize>();
            source.floor_char_boundary(line_start + error.column().saturating_sub(1))
        };
        let position = buffer.anchor_after(start + offset);
        let highlight = if source.is_empty() {
            position..position
        } else if offset == source.len() {
            let previous = source
                .trim_end()
                .char_indices()
                .next_back()
                .map_or(0, |(index, _)| index);
            buffer.anchor_after(start + previous)..buffer.anchor_before(start + offset)
        } else {
            let end = source.ceil_char_boundary(offset + 1);
            position..buffer.anchor_before(start + end)
        };
        Self {
            error,
            position,
            highlight,
        }
    }

    fn message(&self, buffer: &MultiBufferSnapshot, count: usize) -> String {
        let point = self.position.to_point(buffer);
        let line = point.row + 1;
        let column = buffer
            .text_summary_for_range::<MBTextSummary, _>(Point::new(point.row, 0)..point)
            .chars
            + 1;
        let error = self.error.to_string();
        let reason = error
            .strip_suffix(&format!(
                " at line {} column {}",
                self.error.line(),
                self.error.column()
            ))
            .unwrap_or(&error);
        let mut message = format!("Invalid JSON at line {line}, column {column} ({reason})");
        if count > 1 {
            message.push_str(&format!(". Skipped {count} invalid selections."));
        }
        message
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Redo, Undo, editor_tests::init_test, test::editor_test_context::EditorTestContext,
    };
    use gpui::TestAppContext;
    use std::num::NonZeroU32;

    #[gpui::test]
    async fn test_json_whole_buffer(cx: &mut TestAppContext) {
        init_test(cx, |settings| {
            settings.defaults.tab_size = NonZeroU32::new(2)
        });
        let mut cx = EditorTestContext::new(cx).await;
        cx.set_state("ˇ { \"n\" : [1,ˇ2] } \n");
        cx.dispatch_action(FormatJson);
        let formatted = "ˇ{\n  \"n\": [\n    1,\n    ˇ2\n  ]\n}\n";
        cx.assert_editor_state(formatted);
        let count = cx.multibuffer(|buffer, cx| buffer.read(cx).edit_count());
        cx.dispatch_action(FormatJson);
        assert_eq!(
            cx.multibuffer(|buffer, cx| buffer.read(cx).edit_count()),
            count
        );
        cx.dispatch_action(MinifyJson);
        cx.assert_editor_state(r#"ˇ{"n":[1,ˇ2]}"#);
        cx.dispatch_action(Undo);
        cx.assert_editor_state(formatted);
        cx.dispatch_action(Redo);
        cx.assert_editor_state(r#"ˇ{"n":[1,ˇ2]}"#);
    }

    #[gpui::test]
    async fn test_json_selections(cx: &mut TestAppContext) {
        init_test(cx, |settings| settings.defaults.hard_tabs = Some(true));
        let mut cx = EditorTestContext::new(cx).await;
        let original = "  data = «ˇ{\"a\":1}»;\nˇtext «[1,2]ˇ» end";
        cx.set_state(original);
        cx.dispatch_action(FormatJson);
        cx.assert_editor_state("  data = «ˇ{\n  \t\"a\": 1\n  }»;\nˇtext «[\n\t1,\n\t2\n]ˇ» end");
        cx.dispatch_action(MinifyJson);
        cx.assert_editor_state(original);
        cx.set_state("before\n«  [1,2]ˇ»\nafter");
        cx.dispatch_action(FormatJson);
        cx.assert_editor_state("before\n«  [\n  \t1,\n  \t2\n  ]ˇ»\nafter");
    }

    #[gpui::test]
    async fn test_json_partial_success_and_error_positions(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        let mut cx = EditorTestContext::new(cx).await;
        let original = "«[ 1,\n2 ]ˇ» 标 «[\"😺\", ]ˇ» / «{]ˇ» «[ 3 ]ˇ»";
        let result = "«[1,2]ˇ» 标 «[\"😺\", ]ˇ» / «{]ˇ» «[3]ˇ»";
        cx.set_state(original);
        cx.dispatch_action(MinifyJson);
        cx.assert_editor_state(result);
        assert!(cx.pending_prompt().is_some_and(|prompt| {
            prompt.0.contains("line 1, column 15") && prompt.0.contains("Skipped 2")
        }));
        cx.simulate_prompt_answer("OK");
        cx.editor(|editor, _, cx| {
            let buffer = editor.buffer.read(cx).snapshot(cx);
            let highlights = editor
                .text_highlights(HighlightKey::JsonError, cx)
                .into_iter()
                .flat_map(|(_, ranges)| ranges)
                .map(|range| buffer.text_for_range(range.clone()).collect::<String>())
                .collect::<Vec<_>>();
            assert_eq!(highlights, ["]", "]"]);
        });
        cx.dispatch_action(Undo);
        cx.assert_editor_state(original);
        cx.editor(|editor, _, cx| {
            assert!(
                editor
                    .text_highlights(HighlightKey::JsonError, cx)
                    .is_none()
            )
        });
        cx.dispatch_action(Redo);
        cx.assert_editor_state(result);
    }

    #[gpui::test]
    async fn test_json_error_scrolls_to_column_without_moving_cursor(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        let mut cx = EditorTestContext::new(cx).await;
        let window = cx.window;
        cx.simulate_window_resize(window, gpui::size(px(200.), px(300.)));
        cx.update_editor(|editor, _, cx| {
            editor.set_soft_wrap_mode(language::language_settings::SoftWrap::None, cx)
        });
        let original = format!("ˇ[\"{}\", ]", "a".repeat(200));
        cx.set_state(&original);
        cx.dispatch_action(MinifyJson);
        cx.simulate_prompt_answer("OK");
        cx.run_until_parked();
        cx.assert_editor_state(&original);
        cx.update_editor(|editor, _, cx| {
            assert!(editor.scroll_position(cx).x > 0.);
        });
    }

    #[gpui::test]
    async fn test_json_actions_require_writable_file_editor(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        let mut editor = EditorTestContext::new(cx).await;
        editor.set_state("ˇ[ 1 ]");
        editor.update_editor(|editor, window, cx| {
            editor.set_read_only(true);
            editor.minify_json(&MinifyJson, window, cx);
            editor.format_json(&FormatJson, window, cx);
            assert!(!editor.supports_json_transforms(cx));
        });
        editor.assert_editor_state("ˇ[ 1 ]");
        let mut excerpts = EditorTestContext::new_multibuffer(cx, ["«[ 1 ]»", "«[ 2 ]»"]);
        excerpts.editor(|editor, _, cx| assert!(!editor.supports_json_transforms(cx)));
    }

    #[gpui::test]
    async fn test_json_invalid_input(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        let mut cx = EditorTestContext::new(cx).await;
        for invalid in [
            "ˇ",
            "ˇ \t",
            "ˇ{}[]",
            "ˇ//comment\n{}",
            "ˇ[1,]",
            "ˇ{\"a\":\n",
        ] {
            cx.set_state(invalid);
            cx.dispatch_action(FormatJson);
            cx.assert_editor_state(invalid);
            assert!(cx.has_pending_prompt());
            cx.simulate_prompt_answer("OK");
        }
        cx.executor().advance_clock(Duration::from_secs(4));
        cx.editor(|editor, _, cx| {
            assert!(
                editor
                    .text_highlights(HighlightKey::JsonError, cx)
                    .is_some()
            )
        });
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.editor(|editor, _, cx| {
            assert!(
                editor
                    .text_highlights(HighlightKey::JsonError, cx)
                    .is_none()
            )
        });
    }
}
