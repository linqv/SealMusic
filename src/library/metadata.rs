use std::{
    fs::File,
    io::{BufReader, Read, Seek, SeekFrom},
    path::Path,
};
#[cfg(target_os = "linux")]
use std::sync::Arc;

use image::{DynamicImage, GenericImageView, RgbaImage};
use jpeg_decoder::{CodingProcess, Decoder as JpegDecoder, PixelFormat};
use lofty::{
    config::ParseOptions,
    error::FileParseError,
    file::{AudioFile, FileType, TaggedFile, TaggedFileExt},
    mp4::{Mp4Codec, Mp4File, Mp4Properties},
    picture::PictureType,
    probe::Probe,
    properties::FileProperties,
    tag::{Accessor, ItemKey},
};

use super::{
    Track, TrackId, TrackOrigin,
    lyrics::{LyricLine, read_lyrics},
};

const MAX_COVER_DIMENSION: u32 = 320;
const MAX_COVER_SOURCE_DIMENSION: u16 = 8192;
const MAX_COVER_DECODE_BYTES: usize = 64 * 1024 * 1024;
const AMBIENT_COVER_DIMENSION: u32 = 64;
const AMBIENT_BLUR_SOURCE_DIMENSION: u32 = 32;
const AMBIENT_BOX_BLUR_RADIUS: usize = 3;
const AMBIENT_BOX_BLUR_PASSES: usize = 3;
const PALETTE_COVER_DIMENSION: u32 = 384;
const PALETTE_QUALITY: u8 = 5;
const MAX_RAW_COVER_BYTES: usize = 512 * 1024;

pub fn read_meta_info(path: &Path) -> Result<Track, FileParseError> {
    let tagged = Probe::open(path)?.options(ParseOptions::new().read_cover_art(false)).read()?;
    let tag = tagged.primary_tag().or_else(|| tagged.first_tag());
    let title = tag
        .and_then(Accessor::title)
        .map(|s| slint::SharedString::from(s.as_ref()))
        .unwrap_or_else(|| {
            slint::SharedString::from(
                path.file_stem().unwrap_or_default().to_string_lossy().as_ref(),
            )
        });
    let artist = tag
        .and_then(Accessor::artist)
        .map(|s| slint::SharedString::from(s.as_ref()))
        .unwrap_or_else(|| slint::SharedString::from("unknown"));
    let mut track = Track::new(
        TrackId::local(path),
        TrackOrigin::Local(path.to_owned()),
        title,
        artist,
        tagged.properties().duration(),
    );
    if let Some(album) = tag.and_then(Accessor::album).filter(|s| !s.is_empty()) {
        track.album = slint::SharedString::from(album.as_ref());
    }
    Ok(track)
}

pub const MAX_PALETTE_COLORS: usize = 3;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CoverPalette {
    colors: [[u8; 3]; MAX_PALETTE_COLORS],
    len: u8,
}

impl CoverPalette {
    pub fn as_slice(&self) -> &[[u8; 3]] {
        &self.colors[..usize::from(self.len)]
    }
}

#[derive(Debug, Eq, PartialEq)]
pub struct CoverSource {
    pub bytes: Box<[u8]>,
    pub extension: &'static str,
    pub palette: Option<CoverPalette>,
}

#[derive(Clone)]
pub struct CoverImage {
    pub pixels: slint::SharedPixelBuffer<slint::Rgba8Pixel>,
}

impl From<RgbaImage> for CoverImage {
    fn from(image: RgbaImage) -> Self {
        Self {
            pixels: slint::SharedPixelBuffer::clone_from_slice(
                image.as_raw(),
                image.width(),
                image.height(),
            ),
        }
    }
}

impl CoverImage {
    pub fn into_slint_image(self, max_dim: Option<u32>) -> slint::Image {
        let (w, h) = (self.pixels.width(), self.pixels.height());
        if let Some(limit) = max_dim
            && w.max(h) > limit
            && let Some(view) =
                image::ImageBuffer::<image::Rgba<u8>, &[u8]>::from_raw(w, h, self.pixels.as_bytes())
        {
            let small = image::imageops::thumbnail(&view, limit, limit);
            return slint::Image::from_rgba8(Self::from(small).pixels);
        }
        slint::Image::from_rgba8(self.pixels)
    }

    #[cfg(test)]
    pub fn dimensions(&self) -> (u32, u32) {
        (self.pixels.width(), self.pixels.height())
    }
}

#[derive(Clone)]
pub struct AmbientCovers {
    pub dark: slint::SharedPixelBuffer<slint::Rgb8Pixel>,
    pub light: slint::SharedPixelBuffer<slint::Rgb8Pixel>,
}

impl AmbientCovers {
    #[cfg(test)]
    pub fn dimensions(&self) -> (u32, u32) {
        (self.dark.width(), self.dark.height())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioCodec {
    Flac,
    Alac,
    Wav,
    Aiff,
    Ape,
    WavPack,
    Mp3,
    Aac,
    Vorbis,
    Opus,
    Mpc,
    Speex,
}

impl AudioCodec {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Flac => "FLAC",
            Self::Alac => "ALAC",
            Self::Wav => "WAV",
            Self::Aiff => "AIFF",
            Self::Ape => "APE",
            Self::WavPack => "WV",
            Self::Mp3 => "MP3",
            Self::Aac => "AAC",
            Self::Vorbis => "OGG",
            Self::Opus => "OPUS",
            Self::Mpc => "MPC",
            Self::Speex => "SPEEX",
        }
    }

    pub const fn is_lossless(self) -> bool {
        matches!(
            self,
            Self::Flac | Self::Alac | Self::Wav | Self::Aiff | Self::Ape | Self::WavPack
        )
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AudioQuality {
    pub codec: Option<AudioCodec>,
    pub sample_rate: Option<u32>,
    pub bit_depth: Option<u8>,
    pub bitrate_kbps: Option<u32>,
}

fn format_sample_rate(hz: u32) -> String {
    if hz >= 1000 {
        if hz.is_multiple_of(1000) {
            format!("{}kHz", hz / 1000)
        } else if hz.is_multiple_of(100) {
            format!("{}.{}kHz", hz / 1000, (hz % 1000) / 100)
        } else {
            let formatted = format!("{:.2}", f64::from(hz) / 1000.0);
            let trimmed = formatted.trim_end_matches('0').trim_end_matches('.');
            format!("{trimmed}kHz")
        }
    } else {
        format!("{hz}Hz")
    }
}

impl AudioQuality {
    pub fn is_empty(&self) -> bool {
        self.codec.is_none()
            && self.sample_rate.is_none()
            && self.bit_depth.is_none()
            && self.bitrate_kbps.is_none()
    }

    pub fn with_fallback_sample_rate(mut self, sample_rate: Option<u32>) -> Self {
        if self.sample_rate.is_none() {
            self.sample_rate = sample_rate.filter(|&r| r > 0);
        }
        self
    }

    pub fn display_label(&self) -> slint::SharedString {
        let sr = self.sample_rate.filter(|&r| r > 0).map(format_sample_rate);
        let bd = self.bit_depth.filter(|&b| b > 0);
        let br = self.bitrate_kbps.filter(|&b| b > 0);
        let text = match self.codec {
            Some(codec) if codec.is_lossless() => match (bd, sr) {
                (Some(bits), Some(rate)) => format!("{} · {bits}bit/{rate}", codec.label()),
                (None, Some(rate)) => format!("{} · {rate}", codec.label()),
                (Some(bits), None) => format!("{} · {bits}bit", codec.label()),
                (None, None) => match br {
                    Some(kbps) => format!("{} · {kbps}kbps", codec.label()),
                    None => codec.label().to_owned(),
                },
            },
            Some(codec) => match (br, sr) {
                (Some(kbps), _) => format!("{} · {kbps}kbps", codec.label()),
                (None, Some(rate)) => format!("{} · {rate}", codec.label()),
                (None, None) => codec.label().to_owned(),
            },
            None => match (bd, sr, br) {
                (Some(bits), Some(rate), _) => format!("{bits}bit/{rate}"),
                (_, _, Some(kbps)) => format!("{kbps}kbps"),
                (_, Some(rate), None) => rate,
                _ => String::new(),
            },
        };
        text.into()
    }
}

#[derive(Clone, Default)]
pub struct TrackDetails {
    pub cover: Option<CoverImage>,
    pub ambient: Option<AmbientCovers>,
    pub palette: Option<CoverPalette>,
    pub cover_source: Option<Arc<CoverSource>>,
    pub lyrics: Vec<LyricLine>,
    pub audio_quality: Option<AudioQuality>,
}

impl TrackDetails {
    pub(crate) fn from_cover_bytes(bytes: &[u8]) -> Option<Self> {
        let decoded = decode_cover_full(bytes)?;
        let source = CoverSource::new(bytes, &decoded.cover, decoded.palette)?;
        let mut details = Self::from(decoded);
        details.cover_source = Some(Arc::new(source));
        Some(details)
    }
}

impl From<DecodedCover> for TrackDetails {
    fn from(decoded: DecodedCover) -> Self {
        Self {
            cover: Some(decoded.cover),
            ambient: Some(decoded.ambient),
            palette: decoded.palette,
            ..Self::default()
        }
    }
}

impl CoverSource {
    fn new(bytes: &[u8], cover: &CoverImage, palette: Option<CoverPalette>) -> Option<Self> {
        use image::{
            ExtendedColorType, ImageEncoder, ImageFormat,
            codecs::png::{CompressionType, FilterType, PngEncoder},
        };

        if bytes.len() <= MAX_RAW_COVER_BYTES {
            let extension = match image::guess_format(bytes).ok()? {
                ImageFormat::Png => ".png",
                ImageFormat::Jpeg => ".jpg",
                ImageFormat::Gif => ".gif",
                ImageFormat::WebP => ".webp",
                ImageFormat::Bmp => ".bmp",
                _ => ".bin",
            };
            return Some(Self {
                bytes: bytes.into(),
                extension,
                palette,
            });
        }

        let mut bytes = Vec::new();
        PngEncoder::new_with_quality(&mut bytes, CompressionType::Fast, FilterType::Sub)
            .write_image(
                cover.pixels.as_bytes(),
                cover.pixels.width(),
                cover.pixels.height(),
                ExtendedColorType::Rgba8,
            )
            .ok()?;
        Some(Self {
            bytes: bytes.into_boxed_slice(),
            extension: ".png",
            palette,
        })
    }

    pub(crate) fn render(&self) -> TrackDetails {
        decode_scaled_cover(&self.bytes)
            .map(|image| render_cover(image, self.palette).into())
            .unwrap_or_default()
    }
}

struct DecodedCover {
    pub cover: CoverImage,
    pub ambient: AmbientCovers,
    pub palette: Option<CoverPalette>,
}

// GdkPixbuf's nearest-neighbor scaler starts at half a step and uses 16.16 coordinates.
fn nearest_samples(source: u32, target: u32) -> impl Iterator<Item = u32> {
    let step = (u64::from(source) << 16) / u64::from(target);
    (0..target).map(move |index| ((u64::from(index) * step + step / 2) >> 16) as u32)
}

fn is_palette_sample(r: u8, g: u8, b: u8, a: u8) -> bool {
    a >= 125 && !(r > 250 && g > 250 && b > 250)
}

pub(crate) fn extract_palette(img: &DynamicImage) -> Option<CoverPalette> {
    let (source_width, source_height) = img.dimensions();
    if source_width == 0 || source_height == 0 {
        return None;
    }
    let ratio = source_width as f32 / source_height as f32;
    let size = PALETTE_COVER_DIMENSION;
    let (width, height) = if ratio > 1.0 {
        (size, (size as f32 / ratio) as u32)
    } else {
        ((size as f32 * ratio) as u32, size)
    };
    if width == 0 || height == 0 {
        return None;
    }

    let (format, channels) = if img.color().has_alpha() {
        (color_thief::ColorFormat::Rgba, 4)
    } else {
        (color_thief::ColorFormat::Rgb, 3)
    };
    // Match the scaled Pixbuf byte layout that Amberol passes to color-thief,
    // but materialize only the 1-in-PALETTE_QUALITY sampled pixels instead of a full 384x384 buffer.
    let row_bytes = width as usize * channels;
    let stride = row_bytes.next_multiple_of(4);
    let total_bytes = stride * (height as usize - 1) + row_bytes;
    let total_pixels = total_bytes / channels;
    let step = usize::from(PALETTE_QUALITY);
    let x_samples: Vec<_> = nearest_samples(source_width, width).collect();
    let y_samples: Vec<_> = nearest_samples(source_height, height).collect();
    let mut sampled = Vec::with_capacity((total_pixels / step + 1) * channels);
    let mut has_sample = false;

    for sample_idx in (0..total_pixels).step_by(step) {
        let base = sample_idx * channels;
        let row = base / stride;
        let col_byte = base % stride;
        let mut px = [0u8; 4];
        if col_byte + channels <= row_bytes && col_byte.is_multiple_of(channels) {
            let p = img.get_pixel(x_samples[col_byte / channels], y_samples[row]).0;
            px[..channels].copy_from_slice(&p[..channels]);
            has_sample = has_sample
                || is_palette_sample(
                    p[0],
                    p[1],
                    p[2],
                    if channels == 4 {
                        p[3]
                    } else {
                        255
                    },
                );
        } else {
            for (c, slot) in px[..channels].iter_mut().enumerate() {
                let pos = base + c;
                let r = pos / stride;
                let cb = pos % stride;
                if cb < row_bytes {
                    let p = img.get_pixel(x_samples[cb / channels], y_samples[r]).0;
                    *slot = p[cb % channels];
                    has_sample = has_sample
                        || is_palette_sample(
                            p[0],
                            p[1],
                            p[2],
                            if channels == 4 {
                                p[3]
                            } else {
                                255
                            },
                        );
                }
            }
        }
        sampled.extend_from_slice(&px[..channels]);
    }

    if !has_sample {
        return None;
    }
    let palette = color_thief::get_palette(&sampled, format, 1, 4).ok()?;
    let mut colors = [[0u8; 3]; MAX_PALETTE_COLORS];
    let mut len = 0usize;
    for c in palette.into_iter().take(MAX_PALETTE_COLORS) {
        colors[len] = [c.r, c.g, c.b];
        len += 1;
    }
    (len > 0).then_some(CoverPalette {
        colors,
        len: len as u8,
    })
}

fn decode_jpeg(bytes: &[u8]) -> Option<DynamicImage> {
    let mut decoder = JpegDecoder::new(bytes);
    decoder.read_info().ok()?;
    let info = decoder.info()?;
    let longest = info.width.max(info.height);
    if info.width == 0
        || info.height == 0
        || longest > MAX_COVER_SOURCE_DIMENSION
        || usize::from(info.width) * usize::from(info.height) * info.pixel_format.pixel_bytes()
            > MAX_COVER_DECODE_BYTES
    {
        return None;
    }
    // Progressive JPEGs still need full-size coefficient buffers, even with a scaled output.
    let (width, height) = if info.coding_process == CodingProcess::DctSequential
        && u32::from(longest) >= 2 * MAX_COVER_DIMENSION
    {
        decoder.scale(MAX_COVER_DIMENSION as u16, MAX_COVER_DIMENSION as u16).ok()?
    } else {
        (info.width, info.height)
    };
    decoder.set_max_decoding_buffer_size(MAX_COVER_DECODE_BYTES);
    let pixels = decoder.decode().ok()?;
    let (width, height) = (u32::from(width), u32::from(height));
    match info.pixel_format {
        PixelFormat::RGB24 => {
            image::RgbImage::from_raw(width, height, pixels).map(DynamicImage::ImageRgb8)
        }
        PixelFormat::L8 => {
            image::GrayImage::from_raw(width, height, pixels).map(DynamicImage::ImageLuma8)
        }
        PixelFormat::L16 => {
            let luma: Vec<u8> = pixels.as_chunks::<2>().0.iter().map(|pair| pair[0]).collect();
            image::GrayImage::from_raw(width, height, luma).map(DynamicImage::ImageLuma8)
        }
        PixelFormat::CMYK32 => {
            let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
            for &[c, m, y, k] in pixels.as_chunks::<4>().0 {
                let k = u16::from(k);
                rgb.push(((u16::from(c) * k) / 255) as u8);
                rgb.push(((u16::from(m) * k) / 255) as u8);
                rgb.push(((u16::from(y) * k) / 255) as u8);
            }
            image::RgbImage::from_raw(width, height, rgb).map(DynamicImage::ImageRgb8)
        }
    }
}

fn decode_scaled_cover(bytes: &[u8]) -> Option<DynamicImage> {
    let img = if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        decode_jpeg(bytes)?
    } else {
        let mut reader =
            image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format().ok()?;
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(MAX_COVER_DECODE_BYTES as u64);
        limits.max_image_width = Some(u32::from(MAX_COVER_SOURCE_DIMENSION));
        limits.max_image_height = limits.max_image_width;
        reader.limits(limits);
        reader.decode().ok()?
    };
    Some(scale_cover(img))
}

fn decode_cover_full(bytes: &[u8]) -> Option<DecodedCover> {
    let img = decode_scaled_cover(bytes)?;
    let palette = extract_palette(&img);
    Some(render_cover(img, palette))
}

fn render_cover(img: DynamicImage, palette: Option<CoverPalette>) -> DecodedCover {
    let cover_rgba = img.into_rgba8();
    let ambient = make_ambient_cover(&cover_rgba);
    let cover = cover_rgba.into();
    crate::trim_allocator();
    DecodedCover {
        cover,
        ambient,
        palette,
    }
}

#[cfg(test)]
pub(crate) fn decode_cover(bytes: &[u8]) -> Option<(CoverImage, Option<CoverPalette>)> {
    decode_cover_full(bytes).map(|decoded| (decoded.cover, decoded.palette))
}

fn box_blur_h(src: &[[u32; 4]], dst: &mut [[u32; 4]], size: usize, radius: usize) {
    let diameter = (2 * radius + 1) as u32;
    let half = diameter / 2;
    for y in 0..size {
        let row = &src[y * size..(y + 1) * size];
        let out = &mut dst[y * size..(y + 1) * size];
        let mut acc = [0u32; 4];
        for k in 0..=radius {
            for c in 0..4 {
                acc[c] += row[0][c];
            }
            if k > 0 {
                let rk = k.min(size - 1);
                for c in 0..4 {
                    acc[c] += row[rk][c];
                }
            }
        }
        for (x, pixel) in out.iter_mut().enumerate() {
            for (dst_c, &acc_c) in pixel.iter_mut().zip(&acc) {
                *dst_c = (acc_c + half) / diameter;
            }
            let remove_idx = x.saturating_sub(radius);
            let add_idx = (x + radius + 1).min(size - 1);
            for c in 0..4 {
                acc[c] = acc[c] + row[add_idx][c] - row[remove_idx][c];
            }
        }
    }
}

fn box_blur_v(src: &[[u32; 4]], dst: &mut [[u32; 4]], size: usize, radius: usize) {
    let diameter = (2 * radius + 1) as u32;
    let half = diameter / 2;
    for x in 0..size {
        let mut acc = [0u32; 4];
        for k in 0..=radius {
            for c in 0..4 {
                acc[c] += src[x][c];
            }
            if k > 0 {
                let rk = k.min(size - 1);
                for c in 0..4 {
                    acc[c] += src[rk * size + x][c];
                }
            }
        }
        for y in 0..size {
            for c in 0..4 {
                dst[y * size + x][c] = (acc[c] + half) / diameter;
            }
            let remove_idx = y.saturating_sub(radius);
            let add_idx = (y + radius + 1).min(size - 1);
            for c in 0..4 {
                acc[c] = acc[c] + src[add_idx * size + x][c] - src[remove_idx * size + x][c];
            }
        }
    }
}

fn lerp_stop(a: [u8; 4], b: [u8; 4], t: f32) -> [f32; 4] {
    [
        f32::from(a[0]) + (f32::from(b[0]) - f32::from(a[0])) * t,
        f32::from(a[1]) + (f32::from(b[1]) - f32::from(a[1])) * t,
        f32::from(a[2]) + (f32::from(b[2]) - f32::from(a[2])) * t,
        (f32::from(a[3]) + (f32::from(b[3]) - f32::from(a[3])) * t) / 255.0,
    ]
}

fn sample_scrim(stops: [[u8; 4]; 3], t: f32) -> [f32; 4] {
    if t <= 0.55 {
        lerp_stop(stops[0], stops[1], (t / 0.55).clamp(0.0, 1.0))
    } else {
        lerp_stop(stops[1], stops[2], ((t - 0.55) / 0.45).clamp(0.0, 1.0))
    }
}

fn composite_ambient_pixel(rgba: [f32; 4], base: [u8; 3], scrim: [f32; 4]) -> slint::Rgb8Pixel {
    let cover_a = (rgba[3] / 255.0).clamp(0.0, 1.0);
    let scrim_a = scrim[3];
    let blend = |ch: f32, b: u8, s: f32| -> u8 {
        let over_base = ch * cover_a + f32::from(b) * (1.0 - cover_a);
        (over_base * (1.0 - scrim_a) + s * scrim_a).round().clamp(0.0, 255.0) as u8
    };
    slint::Rgb8Pixel::new(
        blend(rgba[0], base[0], scrim[0]),
        blend(rgba[1], base[1], scrim[1]),
        blend(rgba[2], base[2], scrim[2]),
    )
}

fn make_ambient_cover(img: &RgbaImage) -> AmbientCovers {
    const DARK_BASE: [u8; 3] = [0x18, 0x1c, 0x22];
    const LIGHT_BASE: [u8; 3] = [0xee, 0xf1, 0xf7];
    const DARK_SCRIM: [[u8; 4]; 3] =
        [[0x16, 0x1a, 0x20, 0x94], [0x10, 0x13, 0x19, 0xb0], [0x0c, 0x0e, 0x13, 0xc4]];
    const LIGHT_SCRIM: [[u8; 4]; 3] =
        [[0xf4, 0xf6, 0xfa, 0xb8], [0xee, 0xf1, 0xf7, 0xcc], [0xe8, 0xec, 0xf4, 0xd8]];

    let src_dim = AMBIENT_BLUR_SOURCE_DIMENSION as usize;
    let tiny = image::imageops::resize(
        img,
        AMBIENT_BLUR_SOURCE_DIMENSION,
        AMBIENT_BLUR_SOURCE_DIMENSION,
        image::imageops::FilterType::Triangle,
    );
    let mut buf: Vec<[u32; 4]> = tiny
        .pixels()
        .map(|p| [u32::from(p[0]), u32::from(p[1]), u32::from(p[2]), u32::from(p[3])])
        .collect();
    let mut scratch = vec![[0u32; 4]; src_dim * src_dim];
    for _ in 0..AMBIENT_BOX_BLUR_PASSES {
        box_blur_h(&buf, &mut scratch, src_dim, AMBIENT_BOX_BLUR_RADIUS);
        box_blur_v(&scratch, &mut buf, src_dim, AMBIENT_BOX_BLUR_RADIUS);
    }

    let out_dim = AMBIENT_COVER_DIMENSION;
    let mut dark = slint::SharedPixelBuffer::<slint::Rgb8Pixel>::new(out_dim, out_dim);
    let mut light = slint::SharedPixelBuffer::<slint::Rgb8Pixel>::new(out_dim, out_dim);
    let dark_slice = dark.make_mut_slice();
    let light_slice = light.make_mut_slice();

    // 155deg CSS/Slint linear-gradient direction vector: (sin 155°, -cos 155°).
    let angle = 155.0_f32.to_radians();
    let (dx, dy) = (angle.sin(), -angle.cos());
    let span = dx.abs() + dy.abs();
    let max_src = (src_dim - 1) as f32;

    for y in 0..out_dim as usize {
        let v = (y as f32 + 0.5) / out_dim as f32;
        let sy = (v * src_dim as f32 - 0.5).clamp(0.0, max_src);
        let y0 = sy.floor() as usize;
        let y1 = (y0 + 1).min(src_dim - 1);
        let wy = sy - y0 as f32;

        for x in 0..out_dim as usize {
            let u = (x as f32 + 0.5) / out_dim as f32;
            let sx = (u * src_dim as f32 - 0.5).clamp(0.0, max_src);
            let x0 = sx.floor() as usize;
            let x1 = (x0 + 1).min(src_dim - 1);
            let wx = sx - x0 as f32;

            let p00 = buf[y0 * src_dim + x0];
            let p10 = buf[y0 * src_dim + x1];
            let p01 = buf[y1 * src_dim + x0];
            let p11 = buf[y1 * src_dim + x1];
            let mut rgba = [0.0f32; 4];
            for c in 0..4 {
                let top = p00[c] as f32 * (1.0 - wx) + p10[c] as f32 * wx;
                let bot = p01[c] as f32 * (1.0 - wx) + p11[c] as f32 * wx;
                rgba[c] = top * (1.0 - wy) + bot * wy;
            }

            let grad_t = (((u - 0.5) * dx + (v - 0.5) * dy) / span + 0.5).clamp(0.0, 1.0);
            let idx = y * out_dim as usize + x;
            dark_slice[idx] =
                composite_ambient_pixel(rgba, DARK_BASE, sample_scrim(DARK_SCRIM, grad_t));
            light_slice[idx] =
                composite_ambient_pixel(rgba, LIGHT_BASE, sample_scrim(LIGHT_SCRIM, grad_t));
        }
    }

    AmbientCovers {
        dark,
        light,
    }
}

fn scale_cover(img: DynamicImage) -> DynamicImage {
    let longest = img.width().max(img.height());
    if longest >= 2 * MAX_COVER_DIMENSION {
        // Large reductions can average directly into the destination, without a
        // full-width floating-point intermediate. Keep Triangle for small reductions.
        img.thumbnail(MAX_COVER_DIMENSION, MAX_COVER_DIMENSION)
    } else if longest > MAX_COVER_DIMENSION {
        img.resize(MAX_COVER_DIMENSION, MAX_COVER_DIMENSION, image::imageops::FilterType::Triangle)
    } else {
        img
    }
}

fn codec_from_file_type(file_type: FileType) -> Option<AudioCodec> {
    match file_type {
        FileType::Flac => Some(AudioCodec::Flac),
        FileType::Mpeg => Some(AudioCodec::Mp3),
        FileType::Wav => Some(AudioCodec::Wav),
        FileType::Vorbis => Some(AudioCodec::Vorbis),
        FileType::Opus => Some(AudioCodec::Opus),
        FileType::Aac => Some(AudioCodec::Aac),
        FileType::Aiff => Some(AudioCodec::Aiff),
        FileType::Ape => Some(AudioCodec::Ape),
        FileType::WavPack => Some(AudioCodec::WavPack),
        FileType::Mpc => Some(AudioCodec::Mpc),
        FileType::Speex => Some(AudioCodec::Speex),
        _ => None,
    }
}

fn quality_from_properties(file_type: FileType, props: &FileProperties) -> Option<AudioQuality> {
    let quality = AudioQuality {
        codec: codec_from_file_type(file_type),
        sample_rate: props.sample_rate().filter(|&r| r > 0),
        bit_depth: props.bit_depth().filter(|&b| b > 0),
        bitrate_kbps: props
            .audio_bitrate()
            .filter(|&b| b > 0)
            .or_else(|| props.overall_bitrate().filter(|&b| b > 0)),
    };
    (!quality.is_empty()).then_some(quality)
}

fn quality_from_mp4(props: &Mp4Properties) -> Option<AudioQuality> {
    let codec = props.codec().and_then(|c| match c {
        Mp4Codec::AAC => Some(AudioCodec::Aac),
        Mp4Codec::ALAC => Some(AudioCodec::Alac),
        Mp4Codec::FLAC => Some(AudioCodec::Flac),
        Mp4Codec::MP3 => Some(AudioCodec::Mp3),
        _ => None,
    });
    let quality = AudioQuality {
        codec,
        sample_rate: props.sample_rate().filter(|&r| r > 0),
        bit_depth: props.bit_depth().filter(|&b| b > 0),
        bitrate_kbps: props
            .audio_bitrate()
            .filter(|&b| b > 0)
            .or_else(|| props.overall_bitrate().filter(|&b| b > 0)),
    };
    (!quality.is_empty()).then_some(quality)
}

fn read_tagged_and_quality<R: Read + Seek>(
    mut reader: R,
    path_hint: Option<&Path>,
) -> (Option<TaggedFile>, Option<AudioQuality>) {
    let file_type = Probe::new(&mut reader)
        .guess_file_type()
        .ok()
        .and_then(|probe| probe.file_type())
        .or_else(|| path_hint.and_then(FileType::from_path));
    let Some(file_type) = file_type else {
        return (None, None);
    };
    if reader.seek(SeekFrom::Start(0)).is_err() {
        return (None, None);
    }
    if file_type == FileType::Mp4 {
        if let Ok(mp4) = Mp4File::read_from(&mut reader, ParseOptions::new()) {
            let quality = quality_from_mp4(mp4.properties());
            return (Some(TaggedFile::from(mp4)), quality);
        }
        if reader.seek(SeekFrom::Start(0)).is_ok()
            && let Ok(mp4) =
                Mp4File::read_from(&mut reader, ParseOptions::new().read_tags(false))
        {
            return (None, quality_from_mp4(mp4.properties()));
        }
        return (None, None);
    }
    if let Ok(tagged) =
        Probe::with_file_type(&mut reader, file_type).options(ParseOptions::new()).read()
    {
        let quality = quality_from_properties(tagged.file_type(), tagged.properties());
        return (Some(tagged), quality);
    }
    if reader.seek(SeekFrom::Start(0)).is_ok()
        && let Ok(tagged) = Probe::with_file_type(&mut reader, file_type)
            .options(ParseOptions::new().read_tags(false))
            .read()
    {
        let quality = quality_from_properties(tagged.file_type(), tagged.properties());
        return (None, quality);
    }
    (None, None)
}

fn extract_details(
    tagged: Option<&TaggedFile>,
    audio_quality: Option<AudioQuality>,
    path: Option<&Path>,
) -> TrackDetails {
    let tag = tagged.and_then(|file| file.primary_tag().or_else(|| file.first_tag()));
    let picture = tag.and_then(|tag| {
        tag.get_picture_type(PictureType::CoverFront).or_else(|| tag.pictures().first())
    });
    let mut details =
        picture.and_then(|pic| TrackDetails::from_cover_bytes(pic.data())).unwrap_or_default();
    let embedded = tag.and_then(|tag| {
        tag.get_string(ItemKey::UnsyncLyrics).or_else(|| tag.get_string(ItemKey::Lyrics))
    });
    details.lyrics = match path {
        Some(path) => read_lyrics(path, embedded),
        None => super::lyrics::parse_lyrics(embedded.unwrap_or_default()),
    };
    details.audio_quality = audio_quality;
    details
}

pub fn read_details(path: &Path) -> TrackDetails {
    let (tagged, audio_quality) = File::open(path)
        .ok()
        .map(|file| read_tagged_and_quality(BufReader::new(file), Some(path)))
        .unwrap_or((None, None));
    extract_details(tagged.as_ref(), audio_quality, Some(path))
}

#[cfg(target_os = "linux")]
pub fn read_details_from_reader<R: Read + Seek>(reader: R) -> TrackDetails {
    let (tagged, audio_quality) = read_tagged_and_quality(BufReader::new(reader), None);
    extract_details(tagged.as_ref(), audio_quality, None)
}

#[cfg(target_os = "linux")]
fn skip_id3v2(bytes: &[u8]) -> &[u8] {
    if bytes.len() >= 10 && &bytes[..3] == b"ID3" {
        let flags = bytes[5];
        let size = (usize::from(bytes[6] & 0x7F) << 21)
            | (usize::from(bytes[7] & 0x7F) << 14)
            | (usize::from(bytes[8] & 0x7F) << 7)
            | usize::from(bytes[9] & 0x7F);
        let footer = if flags & 0x10 != 0 {
            10
        } else {
            0
        };
        let total = 10usize.saturating_add(size).saturating_add(footer);
        bytes.get(total..).unwrap_or(&[])
    } else {
        bytes
    }
}

#[cfg(target_os = "linux")]
fn parse_mp3_frame_header(header: [u8; 4]) -> Option<(u32, u32, usize)> {
    const MPEG1_L3_BITRATES: [u32; 16] =
        [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 0];
    const MPEG2_L3_BITRATES: [u32; 16] =
        [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160, 0];
    const MPEG1_SR: [u32; 3] = [44_100, 48_000, 32_000];
    const MPEG2_SR: [u32; 3] = [22_050, 24_000, 16_000];
    const MPEG25_SR: [u32; 3] = [11_025, 12_000, 8_000];

    if header[0] != 0xFF || (header[1] & 0xE0) != 0xE0 {
        return None;
    }
    let version = (header[1] >> 3) & 0x03;
    let layer = (header[1] >> 1) & 0x03;
    if version == 1 || layer != 1 {
        return None;
    }
    let br_idx = usize::from((header[2] >> 4) & 0x0F);
    let sr_idx = usize::from((header[2] >> 2) & 0x03);
    if br_idx == 0 || br_idx == 15 || sr_idx == 3 {
        return None;
    }
    let bitrate = if version == 3 {
        MPEG1_L3_BITRATES[br_idx]
    } else {
        MPEG2_L3_BITRATES[br_idx]
    };
    let sample_rate = match version {
        3 => MPEG1_SR[sr_idx],
        2 => MPEG2_SR[sr_idx],
        0 => MPEG25_SR[sr_idx],
        _ => return None,
    };
    let padding = usize::from((header[2] >> 1) & 0x01);
    let coeff = if version == 3 {
        144_000
    } else {
        72_000
    };
    let frame_len = (coeff * bitrate as usize) / sample_rate as usize + padding;
    (frame_len >= 4).then_some((bitrate, sample_rate, frame_len))
}

#[cfg(target_os = "linux")]
pub fn probe_header_quality(bytes: &[u8], fallback_sample_rate: u32) -> Option<AudioQuality> {
    let fallback_sr = (fallback_sample_rate > 0).then_some(fallback_sample_rate);
    let body = skip_id3v2(bytes);

    if body.len() >= 42 && &body[..4] == b"fLaC" {
        let block_type = body[4] & 0x7F;
        let block_len =
            (usize::from(body[5]) << 16) | (usize::from(body[6]) << 8) | usize::from(body[7]);
        if block_type == 0 && block_len >= 34 {
            let info = &body[8..42];
            let sr = (u32::from(info[10]) << 12)
                | (u32::from(info[11]) << 4)
                | (u32::from(info[12]) >> 4);
            let bd = (((info[12] & 0x01) << 4) | (info[13] >> 4)) + 1;
            return Some(AudioQuality {
                codec: Some(AudioCodec::Flac),
                sample_rate: (sr > 0).then_some(sr).or(fallback_sr),
                bit_depth: (bd > 0).then_some(bd),
                bitrate_kbps: None,
            });
        }
    }

    if bytes.len() >= 36 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        let mut offset = 12usize;
        while offset + 8 <= bytes.len() {
            let id = &bytes[offset..offset + 4];
            let chunk_len = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().unwrap())
                as usize;
            let data_start = offset + 8;
            if id == b"fmt " && chunk_len >= 16 && data_start + 16 <= bytes.len() {
                let fmt = &bytes[data_start..data_start + 16];
                let sr = u32::from_le_bytes(fmt[4..8].try_into().unwrap());
                let bd = u16::from_le_bytes(fmt[14..16].try_into().unwrap());
                return Some(AudioQuality {
                    codec: Some(AudioCodec::Wav),
                    sample_rate: (sr > 0).then_some(sr).or(fallback_sr),
                    bit_depth: (bd > 0 && bd <= 64).then_some(bd as u8),
                    bitrate_kbps: None,
                });
            }
            let advance = 8usize.saturating_add(chunk_len).saturating_add(chunk_len & 1);
            if advance == 0 {
                break;
            }
            offset = offset.saturating_add(advance);
        }
    }

    if bytes.len() >= 28 && &bytes[..4] == b"OggS" {
        let segments = usize::from(bytes[26]);
        let payload_start = 27 + segments;
        if let Some(payload) = bytes.get(payload_start..) {
            if payload.len() >= 30 && &payload[..7] == b"\x01vorbis" {
                let sr = u32::from_le_bytes(payload[12..16].try_into().unwrap());
                let nominal = i32::from_le_bytes(payload[20..24].try_into().unwrap());
                return Some(AudioQuality {
                    codec: Some(AudioCodec::Vorbis),
                    sample_rate: (sr > 0).then_some(sr).or(fallback_sr),
                    bit_depth: None,
                    bitrate_kbps: (nominal > 0).then_some((nominal as u32) / 1000),
                });
            }
            if payload.len() >= 8 && &payload[..8] == b"OpusHead" {
                return Some(AudioQuality {
                    codec: Some(AudioCodec::Opus),
                    sample_rate: fallback_sr,
                    bit_depth: None,
                    bitrate_kbps: None,
                });
            }
        }
    }

    let scan_limit = body.len().saturating_sub(4).min(4096);
    for i in 0..=scan_limit {
        if let Some(hdr) = body.get(i..i + 4)
            && let Some((bitrate, sr, frame_len)) =
                parse_mp3_frame_header([hdr[0], hdr[1], hdr[2], hdr[3]])
        {
            let second_ok = body.get(i + frame_len..i + frame_len + 4).is_none_or(|next| {
                parse_mp3_frame_header([next[0], next[1], next[2], next[3]]).is_some()
            });
            if second_ok {
                let frame_slice = &body[i..body.len().min(i + frame_len.min(200))];
                let is_vbr_header = frame_slice.windows(4).any(|w| w == b"Xing" || w == b"VBRI");
                return Some(AudioQuality {
                    codec: Some(AudioCodec::Mp3),
                    sample_rate: Some(sr),
                    bit_depth: None,
                    bitrate_kbps: (!is_vbr_header).then_some(bitrate),
                });
            }
        }
    }

    fallback_sr.map(|sr| AudioQuality {
        sample_rate: Some(sr),
        ..AudioQuality::default()
    })
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;
    #[test]
    fn reads_audio_properties_tags_lyrics_and_cover() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tagged.flac");
        let track = read_meta_info(&path).unwrap();
        assert_eq!(
            (track.title.as_str(), track.artist.as_str(), track.duration.as_secs()),
            ("Fixture title", "Fixture artist", 2)
        );
        let details = read_details(&path);
        assert_eq!(details.cover.unwrap().dimensions(), (2, 3));
        assert_eq!(details.lyrics[0].text, "Embedded line");
        let quality = details.audio_quality.unwrap();
        assert_eq!(quality.codec, Some(AudioCodec::Flac));
        assert!(quality.sample_rate.is_some_and(|r| r > 0));
        assert!(quality.bit_depth.is_some_and(|b| b > 0));
        assert!(quality.display_label().starts_with("FLAC · "));
    }

    #[test]
    fn reads_real_audio_quality_for_aac_and_alac_m4a() {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let aac = read_details(&fixtures.join("aac-lc.m4a")).audio_quality.unwrap();
        assert_eq!(aac.codec, Some(AudioCodec::Aac));
        assert_eq!(aac.sample_rate, Some(16_000));
        assert!(aac.display_label().starts_with("AAC · "));

        let alac = read_details(&fixtures.join("alac.m4a")).audio_quality.unwrap();
        assert_eq!(alac.codec, Some(AudioCodec::Alac));
        assert_eq!(alac.sample_rate, Some(16_000));
        assert_eq!(alac.bit_depth, Some(16));
        assert_eq!(alac.display_label().as_str(), "ALAC · 16bit/16kHz");
    }

    #[test]
    fn formats_audio_quality_labels_for_lossless_and_fallbacks() {
        let lossless = |codec, rate, bits| AudioQuality {
            codec: Some(codec),
            sample_rate: Some(rate),
            bit_depth: Some(bits),
            // Lossless labels ignore the container bitrate.
            bitrate_kbps: Some(3100),
        };
        assert_eq!(
            lossless(AudioCodec::Flac, 96_000, 24).display_label().as_str(),
            "FLAC · 24bit/96kHz"
        );
        assert_eq!(
            lossless(AudioCodec::Wav, 22_050, 16).display_label().as_str(),
            "WAV · 16bit/22.05kHz"
        );
        assert_eq!(AudioQuality::default().display_label().as_str(), "");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn probes_header_quality_for_flac_wav_vorbis_and_mp3_streams() {
        let flac =
            std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tagged.flac"))
                .unwrap();
        let flac_q = probe_header_quality(&flac[..64], 0).unwrap();
        assert_eq!(flac_q.codec, Some(AudioCodec::Flac));
        assert!(flac_q.sample_rate.is_some());
        assert!(flac_q.bit_depth.is_some());

        // Minimal WAV header: 48 kHz, 24-bit stereo.
        let mut wav = b"RIFF".to_vec();
        wav.extend(36u32.to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16u32.to_le_bytes());
        wav.extend([1, 0, 2, 0]);
        wav.extend(48_000u32.to_le_bytes());
        wav.extend(288_000u32.to_le_bytes());
        wav.extend([6, 0, 24, 0]);
        let wav_q = probe_header_quality(&wav, 0).unwrap();
        assert_eq!(wav_q.display_label().as_str(), "WAV · 24bit/48kHz");

        // CBR MPEG1 Layer III 320 kbps, 44.1 kHz (two consecutive frames).
        let frame_len = (144_000 * 320) / 44_100;
        let mut mp3 = vec![0u8; frame_len + 4];
        for pos in [0, frame_len] {
            mp3[pos] = 0xFF;
            mp3[pos + 1] = 0xFB;
            mp3[pos + 2] = 0xE0; // 320 kbps, 44.1 kHz, no padding
        }
        let mp3_q = probe_header_quality(&mp3, 0).unwrap();
        assert_eq!(mp3_q.display_label().as_str(), "MP3 · 320kbps");

        // Xing VBR header frame must not report the header frame's bitrate.
        let mut vbr = mp3.clone();
        vbr[36..40].copy_from_slice(b"Xing");
        let vbr_q = probe_header_quality(&vbr, 0).unwrap();
        assert_eq!(vbr_q.codec, Some(AudioCodec::Mp3));
        assert_eq!(vbr_q.bitrate_kbps, None);
        assert_eq!(vbr_q.display_label().as_str(), "MP3 · 44.1kHz");
    }

    #[test]
    fn decode_cover_downscales_oversized_images() {
        let img = image::RgbaImage::new(1024, 512);
        let mut encoded = Vec::new();
        img.write_to(&mut Cursor::new(&mut encoded), image::ImageFormat::Png).unwrap();
        let (decoded, _) = decode_cover(&encoded).unwrap();
        assert_eq!(decoded.dimensions(), (MAX_COVER_DIMENSION, MAX_COVER_DIMENSION / 2));

        // Craft a minimal PNG IHDR header declaring 9000x9000 (> 8192 limit) so decode_cover
        // rejects it via image::Limits before allocating pixel buffers.
        let mut oversized_png = vec![137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13];
        oversized_png.extend_from_slice(b"IHDR");
        oversized_png.extend_from_slice(&9000u32.to_be_bytes());
        oversized_png.extend_from_slice(&9000u32.to_be_bytes());
        oversized_png.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
        assert!(decode_cover(&oversized_png).is_none());
    }

    #[test]
    fn large_sequential_jpeg_decodes_directly_to_reduced_pixels() {
        let image = image::RgbImage::from_pixel(2048, 1024, image::Rgb([59, 104, 142]));
        let mut jpeg = Cursor::new(Vec::new());
        image.write_to(&mut jpeg, image::ImageFormat::Jpeg).unwrap();

        let thumb = decode_jpeg(jpeg.get_ref()).unwrap();
        assert_eq!(thumb.dimensions(), (512, 256));
        let details = decode_cover_full(jpeg.get_ref()).unwrap();
        assert_eq!(details.cover.dimensions(), (MAX_COVER_DIMENSION, MAX_COVER_DIMENSION / 2));
        assert_eq!(details.ambient.dimensions(), (64, 64));
        assert!(details.palette.is_some());

        let small = image::RgbImage::from_pixel(120, 80, image::Rgb([12, 90, 180]));
        let mut small_jpeg = Cursor::new(Vec::new());
        small.write_to(&mut small_jpeg, image::ImageFormat::Jpeg).unwrap();
        let small_details = decode_cover_full(small_jpeg.get_ref()).unwrap();
        assert_eq!(small_details.cover.dimensions(), (120, 80));
    }

    #[test]
    fn extract_palette_handles_empty_white_and_transparent_covers() {
        let empty = RgbaImage::new(0, 0);
        assert!(extract_palette(&empty.into()).is_none());

        let transparent = RgbaImage::from_pixel(16, 16, image::Rgba([40, 80, 210, 0]));
        assert!(extract_palette(&transparent.into()).is_none());

        let white = image::RgbImage::from_pixel(9, 15, image::Rgb([255, 255, 255]));
        assert!(extract_palette(&white.into()).is_none());
    }

    #[test]
    fn decode_cover_matches_amberol_palettes_for_rgb_and_rgba() {
        let rgb = image::RgbImage::from_fn(9, 15, |x, y| {
            image::Rgb([(x * 22) as u8, (y * 13) as u8, ((x * 27 + y * 11) % 256) as u8])
        });
        let rgb = DynamicImage::from(rgb);
        let rgba = DynamicImage::from(rgb.to_rgba8());
        // Reference outputs from GdkPixbuf nearest-neighbor scaling and color-thief 0.2.2.
        for (image, expected) in [
            (rgb, [[0x56, 0x50, 0x4e], [0x57, 0xcc, 0x72], [0xda, 0x73, 0x5c]]),
            (rgba, [[0x33, 0x58, 0x89], [0x5d, 0x5a, 0x1f], [0x79, 0x61, 0xe6]]),
        ] {
            let mut encoded = Cursor::new(Vec::new());
            image.write_to(&mut encoded, image::ImageFormat::Png).unwrap();
            let (cover, palette) = decode_cover(encoded.get_ref()).unwrap();
            assert_eq!(cover.dimensions(), (9, 15));
            assert_eq!(palette.unwrap().as_slice(), &expected);
        }
    }
}
