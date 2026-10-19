//! Local image artifacts retain accessible text, selection, and viewport behavior.

use super::*;
use crate::clipboard_copy::CopyFormat;
use crate::clipboard_copy::CopyStatus;
use crate::history_cell::AgentMarkdownCell;
use crate::pets::ImageProtocol;
use crate::transcript_view::tests::render;
use crate::transcript_view::tests::text;
use pretty_assertions::assert_eq;
use std::path::Path;

fn image_files() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    image::RgbaImage::from_pixel(400, 240, image::Rgba([220, 30, 20, 255]))
        .save(dir.path().join("plot.png"))
        .unwrap();
    std::fs::write(
        dir.path().join("diagram.svg"),
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="600" height="240"><rect width="600" height="240" fill="#143cdc"/></svg>"##,
    )
    .unwrap();
    dir
}

async fn load_images(
    view: &mut TranscriptView,
    cells: &[Arc<dyn HistoryCell>],
    width: u16,
    height: u16,
    expected: usize,
) -> Buffer {
    let (frames, mut updates) = crate::tui::FrameRequester::test_channel();
    let mut buffer = render(view, cells, width, height);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while view.image_placements().len() < expected {
            view.request_visible_images(&frames, async { true }, None);
            updates.recv().await.unwrap();
            buffer = render(view, cells, width, height);
        }
    })
    .await
    .unwrap();
    buffer
}

fn cell(markdown: &str, cwd: &Path) -> Arc<dyn HistoryCell> {
    Arc::new(AgentMarkdownCell::new(markdown.into(), cwd))
}

#[tokio::test]
async fn markdown_images_keep_png_svg_alt_text_and_surrounding_prose() {
    let dir = image_files();
    let cells = vec![cell(
        "Before.\n\n![Revenue chart](plot.png)\n\nBetween.\n\n![State diagram](diagram.svg)\n\nAfter.",
        dir.path(),
    )];
    let mut view = TranscriptView::default();
    let fallback = render(&mut view, &cells, 100, 100);
    let source = view.layout(&cells, 0).unwrap().text().to_owned();
    assert!(view.image_placements().is_empty());

    view.image_protocol = Some(ImageProtocol::Kitty);
    let graphical = load_images(&mut view, &cells, 100, 100, 2).await;
    assert_eq!(view.layout(&cells, 0).unwrap().text(), source);
    let placements = view.image_placements();
    assert_eq!(placements.len(), 2);
    let displayed = text(&graphical);
    let row = |label| {
        displayed
            .lines()
            .position(|line| line.contains(label))
            .unwrap() as u16
    };
    assert!(row("Before.") < placements[0].area.y);
    assert!(placements[0].area.bottom() <= row("Between."));
    assert!(row("Between.") < placements[1].area.y);
    assert!(placements[1].area.bottom() <= row("After."));

    render(&mut view, &cells, 100, 100);
    for (previous, current) in placements.iter().zip(view.image_placements()) {
        assert!(Arc::ptr_eq(&previous.image, &current.image));
        assert_eq!(previous.area, current.area);
    }
    view.image_protocol = None;
    assert_eq!(render(&mut view, &cells, 100, 100), fallback);
    assert!(view.image_placements().is_empty());
}

#[tokio::test]
async fn markdown_images_keep_multiple_references_in_source_order() {
    let dir = image_files();
    let cells = vec![cell(
        "![First](plot.png) ![Second](diagram.svg) ![](plot.png)",
        dir.path(),
    )];
    let mut view = TranscriptView::default();
    view.image_protocol = Some(ImageProtocol::Kitty);
    load_images(&mut view, &cells, 100, 100, 3).await;
    let placements = view.image_placements();
    assert_eq!(placements.len(), 3);
    assert!(placements[0].area.bottom() <= placements[1].area.y);
    assert!(placements[1].area.bottom() <= placements[2].area.y);
    assert_eq!(
        placements[0].image.pixels.get_pixel(0, 0).0,
        [220, 30, 20, 255]
    );
    assert_eq!(
        placements[1].image.pixels.get_pixel(0, 0).0,
        [20, 60, 220, 255]
    );
    assert_eq!(placements[0].image.pixels, placements[2].image.pixels);
}

#[tokio::test]
async fn markdown_images_preserve_raw_and_missing_file_fallbacks() {
    let dir = image_files();
    let cells = vec![cell(
        "![Present](plot.png)\n\n![Missing](missing.png)",
        dir.path(),
    )];
    let mut view = TranscriptView::default();
    let fallback = render(&mut view, &cells, 80, 50);
    view.image_protocol = Some(ImageProtocol::Kitty);
    let displayed = load_images(&mut view, &cells, 80, 50, 1).await;
    assert_eq!(view.image_placements().len(), 1);
    assert!(text(&displayed).contains("Missing"));
    view.set_presentation(false, HistoryRenderMode::Raw);
    let raw = render(&mut view, &cells, 80, 50);
    assert!(view.image_placements().is_empty());
    assert!(text(&raw).contains("![Present](plot.png)"));
    std::fs::remove_file(dir.path().join("plot.png")).unwrap();
    let cells = vec![cell(
        "![Present](plot.png)\n\n![Missing](missing.png)",
        dir.path(),
    )];
    view.set_presentation(false, HistoryRenderMode::Rich);
    assert_eq!(render(&mut view, &cells, 80, 50), fallback);
    assert!(view.image_placements().is_empty());
}

#[tokio::test]
async fn markdown_images_resize_and_clip_inside_inset_viewports() {
    let dir = image_files();
    image::RgbaImage::from_pixel(400, 800, image::Rgba([220, 30, 20, 255]))
        .save(dir.path().join("plot.png"))
        .unwrap();
    let cells = vec![cell("![Tall chart](plot.png)", dir.path())];
    let mut view = TranscriptView::default();
    view.image_protocol = Some(ImageProtocol::Kitty);
    load_images(&mut view, &cells, 100, 100, 1).await;
    let original = view.image_placements();
    assert_eq!(original.len(), 1);
    render(&mut view, &cells, 2, 100);
    assert!(view.image_placements().is_empty());
    render(&mut view, &cells, 100, 100);
    assert_eq!(view.image_placements()[0].area, original[0].area);

    let short = Rect::new(7, 5, 100, 3);
    view.jump_to_latest();
    view.render(short, &mut Buffer::empty(short), &cells);
    let clipped = view.image_placements();
    assert_eq!(clipped.len(), 1);
    let placement = &clipped[0];
    assert!(placement.first_row > 1);
    assert!(short.contains(placement.area.as_position()));
    assert!(placement.area.right() <= short.right());
    assert!(placement.area.bottom() <= short.bottom());
    view.scroll(&cells, -1);
    view.render(short, &mut Buffer::empty(short), &cells);
    assert_eq!(
        view.image_placements()[0].first_row + 1,
        placement.first_row
    );
}

#[tokio::test]
async fn markdown_images_keep_alt_text_in_copy_and_find() {
    let dir = image_files();
    let cells = vec![cell(
        "Before.\n\n![Revenue **2026**](plot.png)\n\nAfter.",
        dir.path(),
    )];
    let mut view = TranscriptView::default();
    view.image_protocol = Some(ImageProtocol::Kitty);
    load_images(&mut view, &cells, 80, 50, 1).await;
    view.begin_selection(&cells, 2, 0, 1);
    view.extend_selection(79, 49);
    let plain = view.selected_text(&cells).unwrap();
    assert!(plain.contains("Revenue 2026"));
    view.copy_selected_text_with(&cells, &plain, true, |copy, format| {
        let CopyFormat::MarkdownSelection(source) = format else {
            panic!("expected rich selection");
        };
        assert_eq!(copy, plain);
        assert!(source.contains("Revenue **2026**"));
        assert!(copy.contains("Before."));
        assert!(copy.contains("After."));
        assert!(!copy.contains("plot.png"));
        Ok(CopyStatus::Confirmed)
    })
    .unwrap();

    view.begin_search();
    assert!(view.paste_search("Revenue"));
    assert!(!view.advance_search(&cells));
    let found = render(&mut view, &cells, 80, 50);
    assert!(text(&found).contains("Revenue 2026"));
    assert!(view.image_placements().is_empty());
    view.cancel_search();
    render(&mut view, &cells, 80, 50);
    assert_eq!(view.image_placements().len(), 1);
}
