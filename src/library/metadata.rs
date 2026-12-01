use std::{
    fs::File,
    io::{BufReader, Read, Seek, SeekFrom},
    path::Path,
    sync::Arc,
};

use image::{DynamicImage, RgbaImage};
use jpeg_decoder::{CodingProcess, Decoder as JpegDecoder, PixelFormat};
use lofty::{
    config::ParseOptions,
    error::FileParseError,
    file::{AudioFile, FileType, TaggedFile, TaggedFileExt},
    mp4::{Mp4Codec, Mp4File},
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
const AMBIENT_BLUR_SIGMA: f32 = 3.5;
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

#[derive(Debug, Eq, PartialEq)]
pub struct CoverSource {
    pub bytes: Box<[u8]>,
    pub extension: &'static str,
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
    pub fn into_slint_image(self) -> slint::Image {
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioCodec {
    Flac,
    Alac,
    Wav,
    Mp3,
    Aac,
    Vorbis,
}

impl AudioCodec {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Flac => "FLAC",
            Self::Alac => "ALAC",
            Self::Wav => "WAV",
            Self::Mp3 => "MP3",
            Self::Aac => "AAC",
            Self::Vorbis => "OGG",
        }
    }

    pub const fn is_lossless(self) -> bool {
        matches!(self, Self::Flac | Self::Alac | Self::Wav)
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
        let formatted = format!("{:.2}", f64::from(hz) / 1000.0);
        format!("{}kHz", formatted.trim_end_matches('0').trim_end_matches('.'))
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
    pub cover_source: Option<Arc<CoverSource>>,
    pub lyrics: Vec<LyricLine>,
    pub audio_quality: Option<AudioQuality>,
}

impl TrackDetails {
    pub(crate) fn from_cover_bytes(bytes: &[u8]) -> Option<Self> {
        let mut details = decode_cover(bytes)?;
        let source = CoverSource::new(bytes, details.cover.as_ref()?)?;
        details.cover_source = Some(Arc::new(source));
        Some(details)
    }
}

impl CoverSource {
    fn new(bytes: &[u8], cover: &CoverImage) -> Option<Self> {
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
        })
    }

    pub(crate) fn render(&self) -> TrackDetails {
        decode_cover(&self.bytes).unwrap_or_default()
    }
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

fn decode_cover(bytes: &[u8]) -> Option<TrackDetails> {
    let img = decode_scaled_cover(bytes)?;
    let cover_rgba = img.into_rgba8();
    let ambient = make_ambient_cover(&cover_rgba);
    Some(TrackDetails {
        cover: Some(cover_rgba.into()),
        ambient: Some(ambient),
        ..TrackDetails::default()
    })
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

fn composite_ambient_pixel(rgba: [u8; 4], base: [u8; 3], scrim: [f32; 4]) -> slint::Rgb8Pixel {
    let cover_a = f32::from(rgba[3]) / 255.0;
    let scrim_a = scrim[3];
    let blend = |ch: u8, b: u8, s: f32| -> u8 {
        let over_base = f32::from(ch) * cover_a + f32::from(b) * (1.0 - cover_a);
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

    let tiny = image::imageops::resize(
        img,
        AMBIENT_BLUR_SOURCE_DIMENSION,
        AMBIENT_BLUR_SOURCE_DIMENSION,
        image::imageops::FilterType::Triangle,
    );
    let blurred = image::imageops::fast_blur(&tiny, AMBIENT_BLUR_SIGMA);
    let out_dim = AMBIENT_COVER_DIMENSION;
    let upscaled =
        image::imageops::resize(&blurred, out_dim, out_dim, image::imageops::FilterType::Triangle);

    let mut dark = slint::SharedPixelBuffer::<slint::Rgb8Pixel>::new(out_dim, out_dim);
    let mut light = slint::SharedPixelBuffer::<slint::Rgb8Pixel>::new(out_dim, out_dim);
    let dark_slice = dark.make_mut_slice();
    let light_slice = light.make_mut_slice();

    // 155deg CSS/Slint linear-gradient direction vector: (sin 155°, -cos 155°).
    let angle = 155.0_f32.to_radians();
    let (dx, dy) = (angle.sin(), -angle.cos());
    let span = dx.abs() + dy.abs();

    for (x, y, pixel) in upscaled.enumerate_pixels() {
        let u = (x as f32 + 0.5) / out_dim as f32;
        let v = (y as f32 + 0.5) / out_dim as f32;
        let grad_t = (((u - 0.5) * dx + (v - 0.5) * dy) / span + 0.5).clamp(0.0, 1.0);
        let idx = y as usize * out_dim as usize + x as usize;
        dark_slice[idx] =
            composite_ambient_pixel(pixel.0, DARK_BASE, sample_scrim(DARK_SCRIM, grad_t));
        light_slice[idx] =
            composite_ambient_pixel(pixel.0, LIGHT_BASE, sample_scrim(LIGHT_SCRIM, grad_t));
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
        FileType::Aac => Some(AudioCodec::Aac),
        _ => None,
    }
}

fn quality_from_properties(
    codec: Option<AudioCodec>,
    props: &FileProperties,
) -> Option<AudioQuality> {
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
    for read_tags in [true, false] {
        if reader.seek(SeekFrom::Start(0)).is_err() {
            return (None, None);
        }
        let opts = ParseOptions::new().read_tags(read_tags);
        let parsed = if file_type == FileType::Mp4 {
            Mp4File::read_from(&mut reader, opts).ok().map(|mp4| {
                let codec = mp4.properties().codec().and_then(|c| match c {
                    Mp4Codec::AAC => Some(AudioCodec::Aac),
                    Mp4Codec::ALAC => Some(AudioCodec::Alac),
                    Mp4Codec::FLAC => Some(AudioCodec::Flac),
                    Mp4Codec::MP3 => Some(AudioCodec::Mp3),
                    _ => None,
                });
                (TaggedFile::from(mp4), codec)
            })
        } else {
            Probe::with_file_type(&mut reader, file_type).options(opts).read().ok().map(|tagged| {
                let codec = codec_from_file_type(tagged.file_type());
                (tagged, codec)
            })
        };
        if let Some((tagged, codec)) = parsed {
            let quality = quality_from_properties(codec, tagged.properties());
            return (read_tags.then_some(tagged), quality);
        }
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
            let chunk_len =
                u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().unwrap()) as usize;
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
            offset = offset.saturating_add(advance);
        }
    }

    if bytes.len() >= 28 && &bytes[..4] == b"OggS" {
        let segments = usize::from(bytes[26]);
        let payload_start = 27 + segments;
        if let Some(payload) = bytes.get(payload_start..)
            && payload.len() >= 30
            && &payload[..7] == b"\x01vorbis"
        {
            let sr = u32::from_le_bytes(payload[12..16].try_into().unwrap());
            let nominal = i32::from_le_bytes(payload[20..24].try_into().unwrap());
            return Some(AudioQuality {
                codec: Some(AudioCodec::Vorbis),
                sample_rate: (sr > 0).then_some(sr).or(fallback_sr),
                bit_depth: None,
                bitrate_kbps: (nominal > 0).then_some((nominal as u32) / 1000),
            });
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

    use image::GenericImageView;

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

    #[cfg(target_os = "linux")]
    #[test]
    fn probes_header_quality_for_flac_wav_and_mp3_streams() {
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
        let decoded = decode_cover(&encoded).unwrap();
        assert_eq!(
            decoded.cover.unwrap().dimensions(),
            (MAX_COVER_DIMENSION, MAX_COVER_DIMENSION / 2)
        );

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
        let details = decode_cover(jpeg.get_ref()).unwrap();
        assert_eq!(
            details.cover.unwrap().dimensions(),
            (MAX_COVER_DIMENSION, MAX_COVER_DIMENSION / 2)
        );
        let ambient = details.ambient.unwrap();
        assert_eq!((ambient.dark.width(), ambient.dark.height()), (64, 64));

        let small = image::RgbImage::from_pixel(120, 80, image::Rgb([12, 90, 180]));
        let mut small_jpeg = Cursor::new(Vec::new());
        small.write_to(&mut small_jpeg, image::ImageFormat::Jpeg).unwrap();
        let small_details = decode_cover(small_jpeg.get_ref()).unwrap();
        assert_eq!(small_details.cover.unwrap().dimensions(), (120, 80));
    }
}
