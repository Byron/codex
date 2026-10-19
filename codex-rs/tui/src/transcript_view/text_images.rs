//! Substitute previews for labels in the painted rows, retaining logical text for copy and Find.

use super::LogicalLine;
use super::TextLayout;
use super::TextRow;
use crate::history_cell::HistoryCell;
use crate::pets::ImageProtocol;
use crate::terminal_hyperlinks::HyperlinkLine;
use crate::terminal_hyperlinks::project_hyperlink_columns;
use crate::terminal_hyperlinks::source_text_width;
use crate::transcript_image::PreviewKind;
use crate::transcript_image::TranscriptImage;
use crate::transcript_view::image_requests::Request;
use crate::transcript_view::image_requests::TranscriptImages;
use std::ops::Range;
use std::sync::Arc;

#[derive(Clone)]
pub(super) struct InlineImage {
    label: Range<usize>,
    request: Request,
    image: Option<Arc<TranscriptImage>>,
    // First row measured from the end, so prepending a spacer preserves the placement.
    region: Option<(usize, u16)>,
}

const MAX_LAYOUT_IMAGE_BYTES: usize = 16 * 1024 * 1024;

fn retained_bytes(layout: &TextLayout) -> usize {
    layout
        .inline_images
        .iter()
        .filter_map(|i| i.image.as_ref())
        .map(|i| i.pixels.len())
        .sum::<usize>()
        + layout
            .mermaid_images
            .iter()
            .map(|image| image.image.pixels.len())
            .sum::<usize>()
}

pub(in crate::transcript_view) fn attach(
    layout: &mut TextLayout,
    reply: &Arc<dyn HistoryCell>,
    protocol: ImageProtocol,
    cell_size: Option<(u32, u32)>,
    cache: &mut TranscriptImages,
) {
    let mut images: Vec<InlineImage> = Vec::new();
    for ((start, source), line) in layout.logical_sources().zip(&layout.logical) {
        let Some(copy) = &source.copy else { continue };
        for marker in &copy.images {
            let offset = |byte: usize| {
                start + (byte.clamp(source.range.start, source.range.end) - source.range.start)
            };
            let label = offset(marker.label.start)..offset(marker.label.end);
            // Fragments of the same multiline label share the original allocation.
            if let Some(last) = images.last_mut()
                && Arc::ptr_eq(&last.request.path, &marker.path)
            {
                last.label.end = label.end;
                continue;
            }
            let columns = available_width(line, layout.width);
            let request = Request {
                reply: Arc::downgrade(reply),
                path: Arc::clone(&marker.path),
                columns,
                kind: PreviewKind::Inline,
                protocol,
                cell_size,
            };
            images.push(InlineImage {
                label,
                image: cache.fitted(&request, columns),
                request,
                region: None,
            });
        }
    }
    layout.has_markdown_images = !images.is_empty();
    place(layout, images);
}

pub(in crate::transcript_view) fn visible_requests(
    layout: &TextLayout,
    rows: Range<usize>,
) -> impl Iterator<Item = &Request> {
    let visible = layout.rows.get(rows).unwrap_or_default();
    let start = visible.first().map_or(usize::MAX, |r| r.source.start);
    let end = visible
        .last()
        .map_or(/*default*/ 0, |r| r.line_end.unwrap_or(r.source.end));
    let first = layout
        .inline_images
        .partition_point(|i| i.label.end < start);
    layout.inline_images[first..]
        .iter()
        .take_while(move |image| image.label.start <= end)
        .map(|image| &image.request)
        .chain(layout.tool_image.as_deref())
}

pub(in crate::transcript_view) fn regions(
    layout: &TextLayout,
) -> impl Iterator<Item = (usize, u16, &Arc<TranscriptImage>)> {
    let trailing = layout
        .visible_attached_images()
        .scan(layout.rows.len(), |row, image| {
            let start = *row;
            *row += usize::from(image.rows);
            let indent = if layout.image_left_aligned {
                2
            } else {
                (layout.width - image.columns) / 2
            };
            Some((start, indent, image))
        });
    layout
        .inline_images
        .iter()
        .filter_map(|inline| {
            let (distance, indent) = inline.region?;
            let row = layout.rows.len().checked_sub(distance)?;
            Some((row, indent, inline.image.as_ref()?))
        })
        .chain(
            layout
                .embedded_images
                .iter()
                .filter_map(|(distance, indent, image)| {
                    let row = layout.rows.len().checked_sub(*distance)?;
                    Some((row, *indent, image))
                }),
        )
        .chain(
            layout
                .mermaid_images
                .iter()
                .map(|image| (image.start_row, image.column, &image.image)),
        )
        .chain(trailing)
}

/// Dragging past a preview's first row includes its label, even for a one-row image.
pub(super) fn label_end_at(layout: &TextLayout, row: usize, column: u16) -> Option<usize> {
    layout.inline_images.iter().find_map(|inline| {
        let (distance, indent) = inline.region?;
        let image = inline.image.as_ref()?;
        (layout.rows.len().checked_sub(distance) == Some(row)
            && usize::from(column) >= usize::from(indent) + usize::from(image.columns))
        .then_some(inline.label.end)
    })
}

pub(super) fn place(layout: &mut TextLayout, mut images: Vec<InlineImage>) {
    if !images.iter().any(|i| i.image.is_some()) {
        layout.inline_images = images;
        return;
    }
    let mut remaining = MAX_LAYOUT_IMAGE_BYTES.saturating_sub(layout.image_bytes());
    let lines = std::mem::take(&mut layout.logical);
    let mut original = std::mem::take(&mut layout.rows).into_iter().peekable();
    let mut start = 0;
    let mut resume = None;
    let mut pending = images.iter_mut().peekable();
    for line in &lines {
        let end = start + line.origin.range.len();
        let first = layout.rows.len();
        while let Some(inline) = pending.next_if(|i| i.label.start <= end) {
            inline.region = None;
            let Some(image) = &inline.image else { continue };
            if image.pixels.len() > remaining
                || !image.fits(
                    available_width(line, layout.width),
                    inline.request.cell_size,
                )
                || layout.text.get(inline.label.clone()).is_none()
            {
                continue;
            }
            remaining -= image.pixels.len();
            append_fragment(layout, line, start, resume, inline.label.start);
            let mut prefix = if layout.rows.len() == first
                && resume.is_none()
                && line.initial_indent.width() > 0
            {
                &line.initial_indent
            } else {
                &line.subsequent_indent
            };
            let indent = prefix.width();
            inline.region = Some((layout.rows.len(), indent as u16));
            let mut offset = inline.label.start;
            for _ in 0..image.rows {
                layout.insert_presentation_row(layout.rows.len(), offset, indent, prefix.clone());
                prefix = &line.subsequent_indent;
                offset = inline.label.end;
            }
            resume = Some(inline.label.end);
        }
        while let Some(row) = original.next_if(|r| r.source.start <= end) {
            if resume.is_none() {
                layout.rows.push(row);
            }
        }
        if resume.is_some_and(|offset| offset <= end) {
            append_fragment(layout, line, start, resume.take(), end);
            if let Some(row) = layout.rows.last_mut() {
                row.line_end = Some(end);
            }
        }
        start = end + 1;
    }
    layout.logical = lines;
    for image in &mut images {
        if let Some((row, _)) = &mut image.region {
            *row = layout.rows.len() - *row;
        }
    }
    layout.inline_images = images;
}

fn append_fragment(
    layout: &mut TextLayout,
    line: &LogicalLine,
    start: usize,
    resume: Option<usize>,
    end: usize,
) {
    let offset = resume.unwrap_or(start);
    let Some(text) = layout.text.get(offset..end) else {
        return;
    };
    if text.trim().is_empty() {
        return;
    }
    let mut fragment = line.clone();
    let mut left = offset;
    if resume.is_some() {
        fragment.initial_indent = line.subsequent_indent.clone();
        left += text.len() - text.trim_start().len();
    }
    let right = offset + text.trim_end().len();
    fragment.line.line = super::logical::slice_line(&line.line.line, left - start..right - start);
    if !fragment.line.hyperlinks.is_empty() {
        let column = |x| source_text_width(&layout.text[start..x]);
        fragment.line.hyperlinks = project_hyperlink_columns(
            &line.line.hyperlinks,
            column(left)..column(right),
            /*prefix*/ 0,
        );
    }
    fragment.origin.range.start += left - start;
    layout
        .rows
        .extend(super::layout_line(&fragment, left, layout.width));
}

fn available_width(line: &LogicalLine, width: u16) -> u16 {
    let indent = line
        .initial_indent
        .width()
        .max(line.subsequent_indent.width());
    usize::from(width).saturating_sub(indent + usize::from(line.right_reserve)) as u16
}

pub(super) struct MermaidImage {
    pub(super) start_row: usize,
    column: u16,
    image: Arc<TranscriptImage>,
    source: Range<usize>,
}

impl TextLayout {
    pub(in crate::transcript_view) fn with_mermaid_images(
        mut self,
        protocol: ImageProtocol,
    ) -> Self {
        self.mermaid_protocol = Some(protocol);
        let mut offset = 0;
        let mut index = 0;
        while index < self.logical.len() {
            let line = &self.logical[index];
            let source = line
                .origin
                .copy
                .as_ref()
                .filter(|copy| copy.mermaid)
                .and_then(|copy| copy.code_source.clone());
            let Some(source) = source else {
                offset += line.origin.range.len() + 1;
                index += 1;
                continue;
            };
            let start = offset;
            let initial_indent = line.initial_indent.clone();
            let subsequent_indent = line.subsequent_indent.clone();
            let column = line
                .initial_indent
                .width()
                .max(line.subsequent_indent.width());
            let columns = self.width.saturating_sub(
                u16::try_from(column)
                    .unwrap_or(u16::MAX)
                    .saturating_add(line.right_reserve),
            );
            loop {
                offset += self.logical[index].origin.range.len() + 1;
                index += 1;
                if !self.logical.get(index).is_some_and(|line| {
                    line.origin.copy.as_ref().is_some_and(|copy| {
                        copy.mermaid
                            && copy
                                .code_source
                                .as_ref()
                                .is_some_and(|next| Arc::ptr_eq(&source, next))
                    })
                }) {
                    break;
                }
            }
            let Some(image) = crate::mermaid_image::render(&source, columns, protocol) else {
                continue;
            };
            if self.image_bytes() + image.pixels.len() > MAX_LAYOUT_IMAGE_BYTES {
                continue;
            }
            let first = self.rows.partition_point(|row| row.source.start < start);
            let mut matching_rows = self
                .rows
                .iter()
                .enumerate()
                .skip(first)
                .take_while(|(_, row)| row.source.start < offset)
                .filter(|(_, row)| row.line_end.is_some() || !row.source.is_empty());
            let Some((first, _)) = matching_rows.next() else {
                continue;
            };
            let end = matching_rows.last().map_or(first + 1, |(last, _)| last + 1);
            let count = usize::from(image.rows);
            let source = start..offset.saturating_sub(1).min(self.text.len());
            let total = self.rows.len();
            let adjust_distance = |distance: &mut usize| {
                if total - *distance < first {
                    *distance = *distance - (end - first) + count;
                }
            };
            for inline in &mut self.inline_images {
                if let Some((distance, _)) = &mut inline.region {
                    adjust_distance(distance);
                }
            }
            for (distance, _, _) in &mut self.embedded_images {
                adjust_distance(distance);
            }
            self.rows.splice(
                first..end,
                (0..count).map(|row| {
                    // Anchor scrolling within the retained block without inventing selectable glyphs.
                    let anchor = self.text.floor_char_boundary(
                        start
                            + source.len().saturating_sub(1) * row / count.saturating_sub(1).max(1),
                    );
                    TextRow {
                        visual: None,
                        line: HyperlinkLine::new(if row == 0 {
                            initial_indent.clone()
                        } else {
                            subsequent_indent.clone()
                        }),
                        source: anchor..anchor,
                        line_end: None,
                        content_width: self.width,
                        first_column: 0,
                        prefix_columns: 0,
                        marker_only: false,
                        tabs: super::tabs::TabStops::default(),
                    }
                }),
            );
            if let Some(control) = &mut self.disclosure_control
                && control.row >= end
            {
                control.row = control.row - (end - first) + count;
            }
            self.mermaid_images.push(MermaidImage {
                start_row: first,
                column: column as u16,
                image,
                source,
            });
        }
        self
    }

    pub(super) fn image_row_for_offset(&self, offset: usize) -> Option<usize> {
        let image = self
            .mermaid_images
            .iter()
            .find(|image| image.source.contains(&offset))?;
        Some(
            image.start_row
                + (offset - image.source.start) * usize::from(image.image.rows - 1)
                    / image.source.len().saturating_sub(1).max(1),
        )
    }

    pub(in crate::transcript_view) fn image_bytes(&self) -> usize {
        retained_bytes(self)
            + self
                .embedded_images
                .iter()
                .map(|(_, _, image)| image.pixels.len())
                .sum::<usize>()
            + self.image.as_ref().map_or(0, |image| image.pixels.len())
            + self
                .attached_images
                .iter()
                .map(|image| image.pixels.len())
                .sum::<usize>()
    }

    pub(crate) fn add_attached_image(&mut self, image: Arc<TranscriptImage>) {
        if self.image_bytes() + image.pixels.len() <= MAX_LAYOUT_IMAGE_BYTES {
            self.attached_images.push(image);
        }
    }
}
