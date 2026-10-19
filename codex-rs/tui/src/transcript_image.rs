//! Bounded local image previews for the transcript and composer.
//!
//! Only decoded or generated image pixels reach the terminal encoders. Previews are never source text;
//! their reserved rows belong to layout. Uploaded pixels and local transport files survive
//! placement changes, so scrolling only updates the terminal's crop and position.

pub(crate) mod background;
pub(crate) mod composer;
pub(crate) mod local;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io;
use std::io::Cursor;
use std::io::Write;
use std::sync::Arc;

use anyhow::Result;
use crossterm::cursor::MoveTo;
use crossterm::cursor::RestorePosition;
use crossterm::cursor::SavePosition;
use crossterm::queue;
use image::DynamicImage;
use image::ImageFormat;
use image::RgbaImage;
use ratatui::layout::Rect;

use crate::image_decode::Preview;
use crate::pets::ImageProtocol;
use crate::pets::KittyPlacement;

mod kitty;
pub(crate) mod svg;
pub(crate) mod terminal;

const MAX_INPUT_BYTES: usize = 32 * 1024 * 1024;
const MAX_PIXELS: u32 = 4 * 1024 * 1024;
const MAX_DIMENSION: u32 = 4096;
const MAX_ROWS: u32 = 60;
const MAX_CACHE_BYTES: usize = 32 * 1024 * 1024;

struct ImageCacheKey {
    data: Arc<[u8]>,
    width: u16,
    protocol: ImageProtocol,
    cell_size: (u32, u32),
    kind: PreviewKind,
}

#[derive(Default)]
struct ImageCache {
    entries: VecDeque<(ImageCacheKey, Option<Arc<TranscriptImage>>)>,
    bytes: usize,
}

impl ImageCache {
    fn get_or_load(
        &mut self,
        key: ImageCacheKey,
        load: impl FnOnce() -> Option<Arc<TranscriptImage>>,
    ) -> Option<Arc<TranscriptImage>> {
        if let Some(index) = self.entries.iter().position(|(cached, _)| {
            Arc::ptr_eq(&cached.data, &key.data)
                && cached.width == key.width
                && cached.protocol == key.protocol
                && cached.cell_size == key.cell_size
                && cached.kind == key.kind
        }) && let Some(entry) = self.entries.remove(index)
        {
            let image = entry.1.clone();
            self.entries.push_back(entry);
            return image;
        }
        let image = load();
        let bytes = key.data.len()
            + image
                .as_ref()
                .map_or(0, |image| image.pixels.as_raw().len());
        if bytes > MAX_CACHE_BYTES {
            return image;
        }
        while self.entries.len() >= 16 || self.bytes + bytes > MAX_CACHE_BYTES {
            let (key, evicted) = self.entries.pop_front()?;
            self.bytes -= key.data.len()
                + evicted
                    .as_ref()
                    .map_or(0, |image| image.pixels.as_raw().len());
        }
        self.bytes += bytes;
        self.entries.push_back((key, image.clone()));
        image
    }
}

thread_local! {
    static IMAGE_CACHE: RefCell<ImageCache> = RefCell::default();
}

// Separate from the two image ids reserved for pets (0xC0DE and 0xC0DF).
pub(crate) const FIRST_IMAGE_ID: u32 = 0xC100;

#[derive(Debug)]
pub(crate) struct ImagePlacement {
    pub(crate) image: Arc<TranscriptImage>,
    pub(crate) area: Rect,
    pub(crate) first_row: usize,
}

impl ImagePlacement {
    /// Register the same pixels for another frame. The terminal owns the transport file.
    pub(crate) fn registration(&self) -> Self {
        Self {
            image: Arc::clone(&self.image),
            area: self.area,
            first_row: self.first_row,
        }
    }
}

impl PartialEq for ImagePlacement {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.image, &other.image)
            && self.area == other.area
            && self.first_row == other.first_row
    }
}

#[derive(Debug)]
pub(crate) struct TranscriptImage {
    pub(crate) protocol: ImageProtocol,
    /// The terminal determines placement stability even when we override the upload protocol.
    pub(crate) survives_history_insertion: bool,
    pub(crate) columns: u16,
    pub(crate) rows: u16,
    pub(crate) pixels: RgbaImage,
    pub(crate) cell_width: u32,
    pub(crate) cell_height: u32,
}

/// Generated output is larger than an image shown as a tool detail.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PreviewKind {
    Inspected,
    Generated,
    Inline,
    Embedded,
}

impl TranscriptImage {
    pub(crate) fn fits(&self, available_columns: u16, cell_size: Option<(u32, u32)>) -> bool {
        self.columns <= available_columns
            && (self.protocol != ImageProtocol::Sixel
                || cell_size == Some((self.cell_width, self.cell_height)))
    }
}

/// Cache the largest useful terminal rendition of a tool result. On a narrow
/// resize, refit its content without the terminal padding or another file read.
pub(crate) struct PreparedImage {
    pub(crate) image: Arc<TranscriptImage>,
    source_size: (u32, u32),
    content_size: (u32, u32),
}

impl PreparedImage {
    pub(crate) fn load_for_cells(
        file: &local::ImageFile,
        columns: u16,
        protocol: ImageProtocol,
        kind: PreviewKind,
        cell_size: Option<(u32, u32)>,
    ) -> Option<Self> {
        if columns == 0 || (protocol == ImageProtocol::Sixel && cell_size.is_none()) {
            return None;
        }
        let bytes = file.read_bytes()?;
        let source = file.decode_preview(&bytes).or_else(|| {
            let edge = crate::image_decode::MAX_PREVIEW_EDGE;
            let image = svg::render(&bytes, edge, edge, 1.0)?;
            Some(Preview {
                size: image.dimensions(),
                image: DynamicImage::ImageRgba8(image),
            })
        })?;
        Self::fit_for_cells(&source, columns, protocol, kind, cell_size)
    }

    pub(crate) fn fit_for_cells(
        preview: &Preview,
        columns: u16,
        protocol: ImageProtocol,
        kind: PreviewKind,
        cell_size: Option<(u32, u32)>,
    ) -> Option<Self> {
        if columns == 0 {
            return None;
        }
        // Sixel paints physical pixels. Guessing could paint outside the reserved rows.
        let (cell_width, cell_height) = match protocol {
            ImageProtocol::Sixel => cell_size?,
            ImageProtocol::Kitty | ImageProtocol::KittyLocalFile => match kind {
                PreviewKind::Inspected => (8, 16),
                PreviewKind::Generated | PreviewKind::Inline | PreviewKind::Embedded => {
                    cell_size.unwrap_or((8, 16))
                }
            },
        };
        let (width, height) = preview.size;
        let (columns, max_width, max_height) = match (protocol, kind) {
            (
                ImageProtocol::Sixel,
                PreviewKind::Generated | PreviewKind::Inline | PreviewKind::Embedded,
            ) => {
                // Fit the original 160 x 80 pixel budget to the source aspect ratio.
                // The encoder scans each six-row band once per active color, so
                // also bound width times band count (including a partial last band).
                const PIXELS: u32 = 160 * 80;
                const BAND_COLUMNS: u32 = 160 * 80_u32.div_ceil(6);
                let height_at_budget =
                    (u64::from(PIXELS) * u64::from(height) / u64::from(width)).isqrt() as u32;
                let height = height_at_budget
                    .clamp(1, 80)
                    .min(height)
                    .min(6 * cell_height);
                let width = (PIXELS / height).min(BAND_COLUMNS / height.div_ceil(6));
                (columns.min(48), width, height)
            }
            (ImageProtocol::Sixel, PreviewKind::Inspected) => {
                (columns.min(48), 160, 80.min(6 * cell_height))
            }
            (_, PreviewKind::Inspected) => (columns.min(48), 384, 6 * cell_height),
            (_, PreviewKind::Generated | PreviewKind::Inline | PreviewKind::Embedded) => {
                let ratio = f64::from(width) / f64::from(height);
                let max_width = if ratio >= 2.0 {
                    768
                } else if ratio >= 1.01 {
                    480
                } else {
                    400
                };
                let max_height = if crate::tui::fullscreen_virtual_image_base().is_some() {
                    6 * cell_height
                } else {
                    400
                };
                (columns, max_width, max_height)
            }
        };
        let max_width = u32::from(columns).saturating_mul(cell_width).min(max_width);
        let max_height = max_height.min(crate::image_decode::MAX_PREVIEW_EDGE);
        let mut pixels = preview.thumbnail(max_width, max_height).into_rgba8();
        let content_size = pixels.dimensions();
        if kind != PreviewKind::Inspected && protocol != ImageProtocol::Sixel {
            pixels = pad_to_cells(pixels, cell_width, cell_height);
        }
        let image = Arc::new(TranscriptImage {
            protocol,
            survives_history_insertion: protocol.survives_history_insertion(),
            columns: pixels.width().div_ceil(cell_width) as u16,
            rows: pixels.height().div_ceil(cell_height) as u16,
            pixels,
            cell_width,
            cell_height,
        });
        Some(Self {
            image,
            content_size,
            source_size: preview.size,
        })
    }

    pub(crate) fn for_columns(
        &self,
        columns: u16,
        kind: PreviewKind,
    ) -> Option<Arc<TranscriptImage>> {
        let image = &self.image;
        if columns >= image.columns {
            return Some(Arc::clone(image));
        }
        let (width, height) = self.content_size;
        let pixels = image::imageops::crop_imm(&image.pixels, 0, 0, width, height).to_image();
        let preview = Preview {
            image: DynamicImage::ImageRgba8(pixels),
            size: self.source_size,
        };
        let cells = Some((image.cell_width, image.cell_height));
        Self::fit_for_cells(&preview, columns, image.protocol, kind, cells).map(|p| p.image)
    }
}

impl TranscriptImage {
    pub(crate) fn from_data(
        data: &Arc<[u8]>,
        width: u16,
        protocol: ImageProtocol,
    ) -> Option<Arc<Self>> {
        let cell_size = crate::tui::image_cells::terminal_cell_size();
        let cell_size = match protocol {
            ImageProtocol::Sixel => cell_size?,
            _ => cell_size.unwrap_or((8, 16)),
        };
        let key = ImageCacheKey {
            data: Arc::clone(data),
            width,
            protocol,
            cell_size,
            kind: PreviewKind::Embedded,
        };
        IMAGE_CACHE.with(|cache| {
            cache.borrow_mut().get_or_load(key, || {
                Self::from_bytes_with_cell_size(
                    data,
                    width,
                    protocol,
                    cell_size,
                    PreviewKind::Embedded,
                )
                .map(Arc::new)
            })
        })
    }

    fn from_bytes_with_cell_size(
        data: &[u8],
        width: u16,
        protocol: ImageProtocol,
        (cell_width, cell_height): (u32, u32),
        kind: PreviewKind,
    ) -> Option<Self> {
        let columns = width.saturating_sub(2);
        if columns == 0
            || data.len() > MAX_INPUT_BYTES
            || cell_width == 0
            || cell_height == 0
            || cell_width > 128
            || cell_height > 256
        {
            return None;
        }
        // The sprite encoder scans each active color per Sixel band. Bound both its CPU
        // work and worst-case output even with large terminal cells or high-entropy images.
        let (max_width, max_height) = match protocol {
            ImageProtocol::Sixel => (
                (u32::from(columns.min(48)) * cell_width).min(160),
                (6 * cell_height).min(80),
            ),
            ImageProtocol::Kitty | ImageProtocol::KittyLocalFile => (
                (u32::from(columns) * cell_width).min(MAX_DIMENSION),
                (MAX_ROWS * cell_height).min(MAX_DIMENSION),
            ),
        };
        let pixels = if image::guess_format(data).is_ok() {
            let image = decode_image(data)?;
            let (max_width, max_height) = match (protocol, kind) {
                (ImageProtocol::Sixel, _) | (_, PreviewKind::Embedded) => (max_width, max_height),
                (_, PreviewKind::Inspected) => {
                    (max_width.min(384), max_height.min(6 * cell_height))
                }
                (_, PreviewKind::Generated | PreviewKind::Inline) => {
                    let ratio = f64::from(image.width()) / f64::from(image.height());
                    let width = if ratio >= 2.0 {
                        768
                    } else if ratio >= 1.01 {
                        480
                    } else {
                        400
                    };
                    let height = if crate::tui::fullscreen_virtual_image_base().is_some() {
                        6 * cell_height
                    } else {
                        400
                    };
                    (max_width.min(width), max_height.min(height))
                }
            };
            let (width, height) = fitted_size(
                image.width() as f32,
                image.height() as f32,
                max_width,
                max_height,
            )?;
            image.thumbnail(width, height).to_rgba8()
        } else {
            let scale = match protocol {
                ImageProtocol::Sixel => 1.0,
                ImageProtocol::Kitty | ImageProtocol::KittyLocalFile => cell_height as f32 / 16.0,
            };
            svg::render(data, max_width, max_height, scale)?
        };
        Some(Self {
            protocol,
            survives_history_insertion: protocol.survives_history_insertion(),
            columns: pixels.width().div_ceil(cell_width) as u16,
            rows: pixels.height().div_ceil(cell_height) as u16,
            pixels,
            cell_width,
            cell_height,
        })
    }

    /// Draw only the visible vertical slice, never covering the prompt header or composer.
    pub(crate) fn draw_tmux(
        &self,
        writer: &mut impl Write,
        area: Rect,
        first_row: usize,
        placement: KittyPlacement,
    ) -> Result<Option<tempfile::NamedTempFile>> {
        let (top, bottom) = match self.protocol {
            ImageProtocol::Sixel => (
                first_row as u32 * self.cell_height,
                (first_row as u32 + u32::from(area.height)) * self.cell_height,
            ),
            // Kitty scales the entire raster to r=rows; clip at those scaled boundaries.
            ImageProtocol::Kitty | ImageProtocol::KittyLocalFile => (
                first_row as u32 * self.pixels.height() / u32::from(self.rows),
                (first_row as u32 + u32::from(area.height)) * self.pixels.height()
                    / u32::from(self.rows),
            ),
        };
        let top = top.min(self.pixels.height());
        let height = bottom.min(self.pixels.height()) - top;
        if height == 0 {
            return Ok(None);
        }
        let cropped =
            image::imageops::crop_imm(&self.pixels, 0, top, self.pixels.width(), height).to_image();
        let mut file = None;
        // Encoding and temp-file failures must not abort the TUI. Only writes to the actual
        // terminal below are fatal; the existing text entry remains usable without its preview.
        let payload = (|| -> Result<_> {
            Ok(match self.protocol {
                ImageProtocol::Kitty => {
                    let mut png = std::io::Cursor::new(Vec::new());
                    DynamicImage::ImageRgba8(cropped).write_to(&mut png, ImageFormat::Png)?;
                    crate::pets::kitty_transmit_png_bytes(
                        png.get_ref(),
                        self.columns,
                        area.height,
                        placement,
                    )?
                    .into_bytes()
                }
                ImageProtocol::KittyLocalFile => {
                    let mut png = tempfile::Builder::new().suffix(".png").tempfile()?;
                    DynamicImage::ImageRgba8(cropped).write_to(&mut png, ImageFormat::Png)?;
                    png.flush()?;
                    let command = crate::pets::kitty_transmit_png_file_with_id(
                        png.path(),
                        self.columns,
                        area.height,
                        placement,
                    )?;
                    file = Some(png);
                    command.into_bytes()
                }
                ImageProtocol::Sixel => {
                    crate::pets::encode_rgba(cropped.as_raw(), cropped.width(), cropped.height())?
                }
            })
        })();
        let Ok(payload) = payload else {
            return Ok(None);
        };
        queue!(writer, SavePosition)?;
        placement.draw(writer, area, &payload)?;
        queue!(writer, RestorePosition)?;
        Ok(file)
    }

    /// Sixel has no retained-image placement commands, so redraw its visible pixels.
    fn draw_sixel(&self, writer: &mut impl Write, area: Rect, first_row: usize) -> io::Result<()> {
        let first_row = first_row.min(usize::from(self.rows)) as u32;
        let top = (first_row * self.cell_height).min(self.pixels.height());
        let bottom =
            ((first_row + u32::from(area.height)) * self.cell_height).min(self.pixels.height());
        let height = bottom - top;
        if height == 0 || area.is_empty() {
            return Ok(());
        }
        let cropped =
            image::imageops::crop_imm(&self.pixels, 0, top, self.pixels.width(), height).to_image();
        // Asset failures preserve the text fallback; only terminal writes are fatal.
        let Ok(payload) =
            crate::pets::encode_rgba(cropped.as_raw(), cropped.width(), cropped.height())
        else {
            return Ok(());
        };
        queue!(writer, SavePosition, MoveTo(area.x, area.y))?;
        writer.write_all(&payload)?;
        queue!(writer, RestorePosition)
    }
}

/// Kitty stretches a placement to whole cells. Fill the last partial cells
/// with transparency so the fitted pixels keep their scale even when clipped.
fn pad_to_cells(pixels: RgbaImage, cell_width: u32, cell_height: u32) -> RgbaImage {
    let width = pixels.width().next_multiple_of(cell_width);
    let height = pixels.height().next_multiple_of(cell_height);
    // Bound the allocation even for implausible terminal-reported cell sizes.
    if pixels.dimensions() == (width, height) || u64::from(width) * u64::from(height) > 1024 * 1024
    {
        return pixels;
    }
    let mut canvas = RgbaImage::new(width, height);
    image::imageops::replace(&mut canvas, &pixels, /*x*/ 0, /*y*/ 0);
    canvas
}

pub(crate) fn decode_image(data: &[u8]) -> Option<DynamicImage> {
    if data.len() > MAX_INPUT_BYTES {
        return None;
    }
    let reader = image::ImageReader::new(Cursor::new(data))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_INPUT_BYTES as u64);
    crate::image_decode::decode_oriented(reader, limits).ok()
}

pub(crate) fn validate_image(data: &[u8]) -> bool {
    if image::guess_format(data).is_ok() {
        decode_image(data).is_some()
    } else {
        svg::parse(data).is_some()
    }
}

fn fitted_size(width: f32, height: f32, max_width: u32, max_height: u32) -> Option<(u32, u32)> {
    if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
        return None;
    }
    let scale = 1.0_f32
        .min(max_width as f32 / width)
        .min(max_height as f32 / height)
        .min((MAX_PIXELS as f32 / (width * height)).sqrt());
    let width = (width * scale).floor().max(1.0) as u32;
    let height = (height * scale).floor().max(1.0) as u32;
    (width <= max_width && height <= max_height && width.checked_mul(height)? <= MAX_PIXELS)
        .then_some((width, height))
}

#[cfg(test)]
#[path = "transcript_image_tests.rs"]
mod tests;

#[cfg(test)]
mod embedded_tests {
    use super::*;
    use image::ImageFormat;
    use pretty_assertions::assert_eq;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut data = Cursor::new(Vec::new());
        RgbaImage::from_pixel(width, height, image::Rgba([255, 0, 0, 255]))
            .write_to(&mut data, ImageFormat::Png)
            .unwrap();
        data.into_inner()
    }

    #[test]
    fn kitty_charts_use_available_width_and_readable_height() {
        let data = png(1600, 1000);
        for protocol in [ImageProtocol::Kitty, ImageProtocol::KittyLocalFile] {
            let image = TranscriptImage::from_bytes_with_cell_size(
                &data,
                102,
                protocol,
                (8, 16),
                PreviewKind::Embedded,
            )
            .unwrap();
            assert_eq!((image.columns, image.rows), (100, 32));
            assert_eq!(image.pixels.dimensions(), (800, 500));
            let retina = TranscriptImage::from_bytes_with_cell_size(
                &data,
                102,
                protocol,
                (16, 32),
                PreviewKind::Embedded,
            )
            .unwrap();
            assert_eq!((retina.columns, retina.rows), (100, 32));
            assert_eq!(retina.pixels.dimensions(), (1600, 1000));
        }
    }

    #[test]
    fn previews_bound_height_rasters_and_sixel_work() {
        let tall = TranscriptImage::from_bytes_with_cell_size(
            &png(100, 5000),
            102,
            ImageProtocol::Kitty,
            (8, 16),
            PreviewKind::Embedded,
        )
        .unwrap();
        assert_eq!(tall.rows, 60);
        let sixel = TranscriptImage::from_bytes_with_cell_size(
            &png(1600, 1000),
            102,
            ImageProtocol::Sixel,
            (8, 16),
            PreviewKind::Embedded,
        )
        .unwrap();
        assert_eq!(sixel.pixels.dimensions(), (128, 80));
        assert!(sixel.rows <= 6 && sixel.columns <= 48);
        let (width, height) = fitted_size(50_000.0, 50_000.0, 4096, 4096).unwrap();
        assert!(width * height <= MAX_PIXELS);
        assert!(fitted_size(f32::INFINITY, 100.0, 4096, 4096).is_none());
    }

    #[test]
    fn invalid_input_keeps_text_fallback() {
        for data in [b"not an image".as_slice(), &png(32, 32)[..30]] {
            assert!(!validate_image(data));
            assert!(
                TranscriptImage::from_data(&Arc::from(data), 100, ImageProtocol::Kitty).is_none()
            );
        }
        assert!(decode_image(&vec![0; MAX_INPUT_BYTES + 1]).is_none());
        for (width, cell_size) in [(2, (8, 16)), (100, (0, 16)), (100, (8, 257))] {
            assert!(
                TranscriptImage::from_bytes_with_cell_size(
                    &png(32, 32),
                    width,
                    ImageProtocol::Kitty,
                    cell_size,
                    PreviewKind::Embedded,
                )
                .is_none()
            );
        }
    }

    #[test]
    fn data_cache_uses_arc_identity_and_counts_encoded_bytes_even_for_failures() {
        let data: Arc<[u8]> = png(32, 32).into();
        let key = |data: &Arc<[u8]>| ImageCacheKey {
            data: Arc::clone(data),
            width: 100,
            protocol: ImageProtocol::Kitty,
            cell_size: (8, 16),
            kind: PreviewKind::Embedded,
        };
        let image = TranscriptImage::from_data(&data, 100, ImageProtocol::Kitty).unwrap();
        let unchanged = TranscriptImage::from_data(&data, 100, ImageProtocol::Kitty).unwrap();
        assert!(Arc::ptr_eq(&image, &unchanged));
        let separate: Arc<[u8]> = data.to_vec().into();
        let separately_loaded =
            TranscriptImage::from_data(&separate, 100, ImageProtocol::Kitty).unwrap();
        assert!(!Arc::ptr_eq(&image, &separately_loaded));

        let mut cache = ImageCache::default();
        cache.get_or_load(key(&data), || None);
        assert_eq!(cache.bytes, data.len());
        assert!(
            cache
                .get_or_load(key(&data), || panic!("failed data was decoded again"))
                .is_none()
        );
        let oversized: Arc<[u8]> = vec![0; MAX_CACHE_BYTES].into();
        let uncached = cache
            .get_or_load(key(&oversized), || Some(Arc::clone(&image)))
            .unwrap();
        assert!(Arc::ptr_eq(&uncached, &image));
        assert_eq!(cache.entries.len(), 1);
        assert_eq!(cache.bytes, data.len());
    }
}
