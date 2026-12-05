//! Wrapping estimated lines on another thread. A [`WrapJob`] carries the text of some estimated
//! lines and what their breaks depend on; the wrapper takes back each result whose line still has
//! that text and is still estimated, so edits made meanwhile only cost the lines they touched.

use std::cell::Cell;
use std::ops::Range;
use std::sync::Arc;

use gpui::{Font, Pixels};
use sum_tree::{Bias, SumTree};

use super::measurements::WidthMeasurements;
use super::wrap_width::MeasuredWrap;
use super::{
    BufferRows, LineItem, TextWrapper, WrapHint, WrappingIndent, measured_wrap_hinted, native_width,
};
use crate::input::RopeExt as _;
use crate::input::tab_stops::tab_stop_width;

/// What the breaks of a line depend on besides its text.
#[derive(Clone, PartialEq)]
struct Geometry {
    font: Font,
    font_size: Pixels,
    wrap_width: Pixels,
    tab_size: usize,
}

/// Estimated lines to wrap off the UI thread.
pub(crate) struct WrapJob {
    geometry: Geometry,
    text_system: Arc<gpui::TextSystem>,
    lines: Vec<(usize, String)>,
}

/// One line a [`WrapJob`] wrapped, with the text it wrapped.
pub(crate) struct WrappedLine {
    row: usize,
    text: String,
    wrap: MeasuredWrap,
}

/// What a [`WrapJob`] found.
pub(crate) struct WrappedLines {
    geometry: Geometry,
    lines: Vec<WrappedLine>,
}

impl WrapJob {
    /// Wraps the lines by their shaped widths, as the wrapper itself would.
    pub(crate) fn run(self) -> WrappedLines {
        let text_system = gpui::WindowTextSystem::new(self.text_system.clone());
        let Geometry {
            font,
            font_size,
            tab_size,
            ..
        } = self.geometry.clone();
        let tab_stop = tab_stop_width(&text_system, &font, font_size, tab_size);
        let mut measurements = WidthMeasurements::default();
        let hint = Cell::new(WrapHint::default());
        self.run_with(|line, width| {
            measured_wrap_hinted(line, width, WrappingIndent::Same, &hint, |text| {
                measurements.measure(text, || {
                    native_width(&text_system, text, &font, font_size, tab_stop)
                })
            })
        })
    }

    /// `run` with the wrapping of one line given.
    fn run_with(self, mut wrap: impl FnMut(&str, Pixels) -> MeasuredWrap) -> WrappedLines {
        let width = self.geometry.wrap_width;
        WrappedLines {
            lines: self
                .lines
                .into_iter()
                .map(|(row, text)| WrappedLine {
                    row,
                    wrap: wrap(&text, width),
                    text,
                })
                .collect(),
            geometry: self.geometry,
        }
    }
}

impl TextWrapper {
    fn geometry(&self) -> Option<Geometry> {
        Some(Geometry {
            font: self.font.clone(),
            font_size: self.font_size,
            wrap_width: self.wrap_width?,
            tab_size: self.tab_size,
        })
    }

    /// Whether estimated lines can be wrapped off this thread: inline element widths and
    /// `WrappingIndent::None` keep the wrapping here.
    fn wraps_elsewhere(&self) -> bool {
        self.wrapping_indent == WrappingIndent::Same && self.inline_metrics.is_empty()
    }

    /// A job for the estimated lines in `rows`, from its start, up to about `max_bytes` of text,
    /// and the buffer line after the last one it took. `None` when no line in `rows` is
    /// estimated, or the lines cannot be wrapped off this thread.
    pub(crate) fn wrap_job(
        &self,
        rows: Range<usize>,
        max_bytes: usize,
        text_system: &Arc<gpui::TextSystem>,
    ) -> Option<(WrapJob, usize)> {
        let geometry = self.geometry()?;
        if !self.wraps_elsewhere() {
            return None;
        }
        let end = rows.end.min(self.lines_count());
        let mut row = self.first_estimated(rows.start, end)?;
        let mut lines = Vec::new();
        let mut bytes = 0;
        let mut cursor = self.lines.cursor::<BufferRows>(&());
        cursor.seek(&BufferRows(row), Bias::Right);
        while row < end && bytes < max_bytes {
            let Some(item) = cursor.item() else {
                break;
            };
            if item.estimated {
                let text = self.text.slice_line(row).to_string();
                bytes += text.len().max(1);
                lines.push((row, text));
                cursor.next();
                row += 1;
                continue;
            }
            let Some(next) = self.first_estimated(row + 1, end) else {
                row = end;
                break;
            };
            row = next;
            cursor.seek_forward(&BufferRows(row), Bias::Right);
        }
        Some((
            WrapJob {
                geometry,
                text_system: text_system.clone(),
                lines,
            },
            row,
        ))
    }

    /// Takes the lines of a finished job whose text and estimate are still current. Returns
    /// the buffer lines it went through, or `None` when it took none.
    pub(crate) fn apply_wrapped(&mut self, done: WrappedLines) -> Option<Range<usize>> {
        if self.geometry().as_ref() != Some(&done.geometry) || !self.wraps_elsewhere() {
            return None;
        }
        let count = self.lines_count();
        let mut items: Vec<(usize, LineItem)> = Vec::new();
        {
            let mut cursor = self.lines.cursor::<BufferRows>(&());
            for line in done.lines {
                if line.row >= count {
                    break;
                }
                if items.last().is_some_and(|(row, _)| *row >= line.row) {
                    continue;
                }
                cursor.seek_forward(&BufferRows(line.row), Bias::Right);
                if !cursor.item().is_some_and(|item| item.estimated)
                    || self.text.slice_line(line.row) != line.text.as_str()
                {
                    continue;
                }
                let mut wrap = Some(line.wrap);
                let item = self.wrapped_line_item(&self.text, line.row, None, &mut |_, _, _, _| {
                    wrap.take()
                        .expect("a line with WrappingIndent::Same is wrapped once")
                });
                items.push((line.row, item));
            }
        }
        let first = items.first()?.0;
        let last = items.last()?.0;
        let mut tree = SumTree::new(&());
        let mut cursor = self.lines.cursor::<BufferRows>(&());
        let mut items = items.into_iter().peekable();
        while let Some((start, item)) = items.next() {
            tree.append(cursor.slice(&BufferRows(start), Bias::Right), &());
            let mut run = vec![item];
            let mut end = start + 1;
            while let Some((_, item)) = items.next_if(|(row, _)| *row == end) {
                run.push(item);
                end += 1;
            }
            cursor.seek_forward(&BufferRows(end), Bias::Right);
            tree.extend(run, &());
        }
        tree.append(cursor.suffix(), &());
        drop(cursor);
        self.lines = tree;
        Some(first..last + 1)
    }
}

#[cfg(test)]
mod tests {
    use super::super::progressive_tests::{document, exact, fake_wrap, progressive, rows};
    use super::*;
    use ropey::Rope;

    fn noop() -> Arc<gpui::TextSystem> {
        Arc::new(gpui::TextSystem::new(Arc::new(gpui::NoopTextSystem::new())))
    }

    fn job(
        wrapper: &TextWrapper,
        rows: Range<usize>,
        max_bytes: usize,
    ) -> Option<(WrapJob, usize)> {
        wrapper.wrap_job(rows, max_bytes, &noop())
    }

    fn wrapped(job: WrapJob) -> WrappedLines {
        job.run_with(|line, width| fake_wrap(line, width, 0, None))
    }

    #[test]
    fn wrapping_every_estimated_line_elsewhere_equals_a_full_wrap() {
        let text = document(500);
        let full = exact(&text);
        let mut partial = progressive(&text, &[100..130]);
        let mut from = 0;
        let mut jobs = 0;
        let estimated: Vec<usize> = (0..partial.lines_count())
            .filter(|row| partial.line(*row).unwrap().estimated)
            .collect();
        let mut covered = Vec::new();
        while let Some((job, next)) = job(&partial, from..usize::MAX, 600) {
            from = next;
            jobs += 1;
            covered.push(partial.apply_wrapped(wrapped(job)).unwrap());
        }
        assert!(
            estimated
                .iter()
                .all(|row| covered.iter().any(|range| range.contains(row)))
        );
        assert!(jobs > 1, "the lines are split into several jobs");
        assert!(!partial.has_estimated());
        assert_eq!(rows(&partial), rows(&full));
        assert_eq!(partial.len(), full.len());
        assert_eq!(partial.longest_row(), full.longest_row());
    }

    #[test]
    fn a_job_takes_only_estimated_lines_and_says_where_to_go_on() {
        let text = document(200);
        let partial = progressive(&text, &[10..20]);
        let (job, next) = job(&partial, 5..usize::MAX, 400).unwrap();
        assert!(job.lines.iter().all(|(row, _)| !(10..20).contains(row)));
        assert!(
            job.lines
                .iter()
                .all(|(row, _)| partial.line(*row).unwrap().estimated)
        );
        let first = job.lines.first().unwrap().0;
        assert!((5..first).all(|row| !partial.line(row).unwrap().estimated));
        assert!(partial.line(first).unwrap().estimated && first >= 5);
        assert_eq!(next, job.lines.last().unwrap().0 + 1);
        let all_but_last: usize = job.lines[..job.lines.len() - 1]
            .iter()
            .map(|(_, text)| text.len().max(1))
            .sum();
        assert!(all_but_last < 400);
    }

    #[test]
    fn a_line_edited_while_its_job_ran_is_not_taken() {
        let text = document(60);
        let mut partial = progressive(&text, &[0..1]);
        let (job, _) = job(&partial, 0..60, usize::MAX).unwrap();
        let row = 3;
        let start = text.line_start_offset(row);
        let mut edited = text.clone();
        edited.insert(start, "changed ");
        partial.update_lines(
            &edited,
            &(start..start),
            &Rope::from("changed "),
            false,
            Some(&[0..1]),
            &mut fake_wrap,
        );
        partial.apply_wrapped(wrapped(job));
        let full = exact(&edited);
        for line in 0..partial.lines_count() {
            let item = partial.line(line).unwrap();
            if !item.estimated {
                assert_eq!(
                    item.wrapped_lines,
                    full.line(line).unwrap().wrapped_lines,
                    "line {line}"
                );
            }
        }
        assert!(
            (0..partial.lines_count())
                .filter(|line| *line != row)
                .all(|line| !partial.line(line).unwrap().estimated)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_job_wraps_as_the_wrapper_does_with_real_shaping() {
        use super::super::tests::{shaping_test_context, test_font};
        let cx = shaping_test_context();
        cx.update(|cx| {
            let line = "The writer opens a draft, reads each paragraph slowly and keeps \
                        every change as a tracked suggestion: fi fl ffi 世界 naïve café.";
            let text = Rope::from(
                (0..120)
                    .map(|n| line.repeat(n % 4 + 1))
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
            let progressive = |cx: &mut gpui::App| {
                let mut wrapper =
                    TextWrapper::new(test_font(), gpui::px(14.), Some(gpui::px(310.)));
                let mut wrap = wrapper.make_wrap_line(false, cx);
                wrapper.update_lines(&text, &(0..0), &text, false, Some(&[0..2]), &mut wrap);
                wrapper
            };
            let mut here = progressive(cx);
            assert!(here.has_estimated());
            while here.refine_lines(0..usize::MAX, None, cx).is_some() {}
            let mut elsewhere = progressive(cx);
            let text_system = cx.text_system().clone();
            let mut from = 0;
            while let Some((job, next)) = elsewhere.wrap_job(from..usize::MAX, 2000, &text_system) {
                from = next;
                elsewhere.apply_wrapped(job.run());
            }
            assert!(!elsewhere.has_estimated());
            assert_eq!(rows(&elsewhere), rows(&here));
        });
    }

    #[test]
    fn a_job_for_another_width_is_dropped() {
        let text = document(80);
        let mut partial = progressive(&text, &[0..1]);
        let (job, _) = job(&partial, 0..80, usize::MAX).unwrap();
        partial.wrap_width = Some(gpui::px(57.));
        assert!(partial.apply_wrapped(wrapped(job)).is_none());
        assert!(partial.has_estimated());
    }

    #[test]
    fn a_job_finished_after_inline_widths_appeared_is_dropped() {
        let text = document(40);
        let mut partial = progressive(&text, &[0..1]);
        let (job, _) = job(&partial, 0..40, usize::MAX).unwrap();
        partial.inline_metrics = std::rc::Rc::from([(0..1, gpui::px(5.))]);
        assert!(partial.apply_wrapped(wrapped(job)).is_none());
        assert!(partial.has_estimated());
    }

    #[test]
    fn continuation_rows_without_indent_keep_the_wrapping_on_this_thread() {
        let text = document(40);
        let mut partial = progressive(&text, &[0..1]);
        partial.wrapping_indent = WrappingIndent::None;
        assert!(job(&partial, 0..40, usize::MAX).is_none());
    }

    #[test]
    fn a_job_for_lines_since_deleted_takes_only_the_lines_left() {
        let text = document(120);
        let mut partial = progressive(&text, &[0..1]);
        let (job, _) = job(&partial, 0..120, usize::MAX).unwrap();
        let cut = text.line_start_offset(100) - 1;
        let mut edited = text.clone();
        edited.remove(cut..text.len());
        partial.update_lines(
            &edited,
            &(cut..text.len()),
            &Rope::new(),
            false,
            Some(&[0..1]),
            &mut fake_wrap,
        );
        partial.apply_wrapped(wrapped(job));
        let full = exact(&edited);
        assert_eq!(partial.lines_count(), full.lines_count());
        for line in 0..partial.lines_count() {
            let item = partial.line(line).unwrap();
            if !item.estimated {
                assert_eq!(item.wrapped_lines, full.line(line).unwrap().wrapped_lines);
            }
        }
    }

    #[test]
    fn inline_element_widths_keep_the_wrapping_on_this_thread() {
        let text = document(40);
        let mut partial = progressive(&text, &[0..1]);
        partial.inline_metrics = std::rc::Rc::from([(0..1, gpui::px(5.))]);
        assert!(job(&partial, 0..40, usize::MAX).is_none());
    }
}
