//! Stock 3D LUT filters for developed JPEG photos.
//!
//! The private Hummer Camera data installs a small curated set under
//! `/usr/local/share/hummer-camera/filters/` with an `index.txt` listing
//! `label|file|size|channels`. Entries are standard cube ordering: red varies
//! fastest (`index = r + size * (g + size * b)`), 8-bit RGB(A) bytes.

use std::fs::File;
use std::path::{Path, PathBuf};

pub const FILTERS_DIR: &str = "/usr/local/share/hummer-camera/filters";

#[derive(Clone, Debug)]
pub struct Filter {
    pub label: String,
    pub path: PathBuf,
    /// Cube edge length, or the number of columns for a vignette table.
    pub size: usize,
    /// 3 or 4 for RGB(A) cube LUTs, 0 for a 17x13 stock vignette gain table.
    pub channels: usize,
}

pub struct Lut {
    size: usize,
    channels: usize,
    data: Vec<u8>,
}

impl Lut {
    pub fn load(filter: &Filter) -> Result<Self, String> {
        let data = std::fs::read(&filter.path).map_err(|error| error.to_string())?;
        let expected = filter.size * filter.size * filter.size * filter.channels;
        if filter.size < 2 || data.len() != expected {
            return Err(format!(
                "{}: {} bytes, expected {expected}",
                filter.path.display(),
                data.len()
            ));
        }
        Ok(Self {
            size: filter.size,
            channels: filter.channels,
            data,
        })
    }

    #[inline]
    fn at(&self, r: usize, g: usize, b: usize) -> [f32; 3] {
        let index = (r + self.size * (g + self.size * b)) * self.channels;
        [
            self.data[index] as f32 / 255.0,
            self.data[index + 1] as f32 / 255.0,
            self.data[index + 2] as f32 / 255.0,
        ]
    }

    /// Trilinear lookup for display-referred RGB in 0..1.
    #[inline]
    pub fn sample(&self, r: f32, g: f32, b: f32) -> [u8; 3] {
        let max = (self.size - 1) as f32;
        let r = (r.clamp(0.0, 1.0) * max).min(max);
        let g = (g.clamp(0.0, 1.0) * max).min(max);
        let b = (b.clamp(0.0, 1.0) * max).min(max);
        let (r0, g0, b0) = (r as usize, g as usize, b as usize);
        let (r1, g1, b1) = ((r0 + 1).min(self.size - 1), (g0 + 1).min(self.size - 1), (b0 + 1).min(self.size - 1));
        let (fr, fg, fb) = (r - r0 as f32, g - g0 as f32, b - b0 as f32);
        let mut out = [0.0f32; 3];
        for (dr, wr) in [(r0, 1.0 - fr), (r1, fr)] {
            for (dg, wg) in [(g0, 1.0 - fg), (g1, fg)] {
                for (db, wb) in [(b0, 1.0 - fb), (b1, fb)] {
                    let weight = wr * wg * wb;
                    let value = self.at(dr, dg, db);
                    for c in 0..3 {
                        out[c] += value[c] * weight;
                    }
                }
            }
        }
        [
            (out[0] * 255.0).round().clamp(0.0, 255.0) as u8,
            (out[1] * 255.0).round().clamp(0.0, 255.0) as u8,
            (out[2] * 255.0).round().clamp(0.0, 255.0) as u8,
        ]
    }
}

/// The filters installed on this phone, in index order; empty when none.
pub fn available() -> Vec<Filter> {
    let dir = std::env::var_os("HUMMER_CAMERA_FILTERS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(FILTERS_DIR));
    let Ok(text) = std::fs::read_to_string(dir.join("index.txt")) else {
        return Vec::new();
    };
    let mut filters = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<_> = line.split('|').collect();
        if parts.len() < 4 {
            continue;
        }
        let Ok(size) = parts[2].parse::<usize>() else { continue };
        let Ok(channels) = parts[3].parse::<usize>() else { continue };
        let path = dir.join(parts[1]);
        let ok = if channels == 0 {
            std::fs::metadata(&path).is_ok_and(|meta| {
                let bytes = meta.len() as usize;
                size >= 2 && bytes % (4 * size) == 0 && bytes / (4 * size) >= 2
            })
        } else {
            let expected = size.saturating_mul(size).saturating_mul(size).saturating_mul(channels);
            std::fs::metadata(&path).is_ok_and(|meta| meta.len() as usize == expected)
        };
        if ok && (channels == 0 || channels == 3 || channels == 4) && size >= 2 {
            filters.push(Filter {
                label: parts[0].to_string(),
                path,
                size,
                channels,
            });
        }
    }
    filters
}

/// Applies `filter` to the JPEG at `path` in place, atomically. The photo is
/// decoded, looked up through the 3D cube, and written back as JPEG.
pub fn apply_file(path: &Path, filter: &Filter) -> Result<(), String> {
    let lut = (filter.channels != 0).then(|| Lut::load(filter)).transpose()?;
    let image = image::ImageReader::open(path)
        .map_err(|error| error.to_string())?
        .decode()
        .map_err(|error| error.to_string())?
        .to_rgb8();
    let (width, height) = image.dimensions();
    let mut pixels = image.into_raw();
    if let Some(lut) = &lut {
        for chunk in pixels.chunks_exact_mut(3) {
            let out = lut.sample(
                chunk[0] as f32 / 255.0,
                chunk[1] as f32 / 255.0,
                chunk[2] as f32 / 255.0,
            );
            chunk.copy_from_slice(&out);
        }
    } else {
        // Stock basictone vignette table: float32 gains, row-major.
        let bytes = std::fs::read(&filter.path).map_err(|error| error.to_string())?;
        let cols = filter.size;
        let rows = bytes.len() / (4 * cols);
        if cols < 2 || rows < 2 || bytes.len() != cols * rows * 4 {
            return Err("bad vignette table".into());
        }
        let gains: Vec<f32> = bytes
            .chunks_exact(4)
            .map(|chunk| f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]).clamp(0.25, 2.0))
            .collect();
        let wmax = width.saturating_sub(1).max(1) as f32;
        let hmax = height.saturating_sub(1).max(1) as f32;
        for y in 0..height as usize {
            let v = y as f32 / hmax * (rows - 1) as f32;
            let y0 = (v as usize).min(rows - 2);
            let fy = v - y0 as f32;
            for x in 0..width as usize {
                let u = x as f32 / wmax * (cols - 1) as f32;
                let x0 = (u as usize).min(cols - 2);
                let fx = u - x0 as f32;
                let g = |cx: usize, cy: usize| gains[cy * cols + cx];
                let top = g(x0, y0) * (1.0 - fx) + g(x0 + 1, y0) * fx;
                let bottom = g(x0, y0 + 1) * (1.0 - fx) + g(x0 + 1, y0 + 1) * fx;
                let gain = top * (1.0 - fy) + bottom * fy;
                let at = (y * width as usize + x) * 3;
                for c in 0..3 {
                    pixels[at + c] = (pixels[at + c] as f32 * gain).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
    }
    let rgb = image::RgbImage::from_raw(width, height, pixels).ok_or("filtered image size mismatch")?;
    let temp = path.with_extension("jpg.filter");
    let mut file = File::create(&temp).map_err(|error| error.to_string())?;
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut file, 92);
    encoder.encode_image(&rgb).map_err(|error| error.to_string())?;
    drop(encoder);
    drop(file);
    std::fs::rename(&temp, path).map_err(|error| error.to_string())?;
    Ok(())
}
