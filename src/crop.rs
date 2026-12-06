//! Software auto-size.
//!
//! The ES-60W does not report the width of the document it pulled through,
//! so the host scans the full feeder width and crops afterwards. The scanner
//! stops at the trailing edge of the paper,
//! so the main job is horizontal: the ES-60W aligns documents to the LEFT
//! edge ("#ADF ALGN LEFT") over a dark backing plate.
//!
//! Algorithm: sample the backing-plate brightness from the right border,
//! mark every column/row in which enough pixels are clearly brighter than
//! the backing, take the widest run of such columns (thin sensor streaks
//! are ignored) and the rows inside it.

use image::DynamicImage;

#[derive(Debug, Clone, Copy)]
pub struct CropParams {
    /// Luma difference from the backing plate that counts as "paper".
    pub threshold: u8,
    /// Fraction of pixels in a column/row that must be paper.
    pub min_fraction: f32,
    /// Extra pixels kept around the detected document.
    pub margin: u32,
}

impl Default for CropParams {
    fn default() -> Self {
        CropParams {
            threshold: 40,
            min_fraction: 0.25,
            margin: 6,
        }
    }
}

fn median(mut v: Vec<u8>) -> u8 {
    if v.is_empty() {
        return 0;
    }
    v.sort_unstable();
    v[v.len() / 2]
}

/// Longest run of `true`, allowing gaps of up to `gap` entries inside it.
fn widest_run(flags: &[bool], gap: usize) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize)> = None;
    let mut start: Option<usize> = None;
    let mut last_true = 0usize;
    for (i, &f) in flags.iter().enumerate() {
        if f {
            if start.is_none() {
                start = Some(i);
            }
            last_true = i;
        } else if let Some(s) = start
            && i - last_true > gap
        {
            if best.is_none_or(|(a, b)| last_true - s > b - a) {
                best = Some((s, last_true));
            }
            start = None;
        }
    }
    if let Some(s) = start
        && best.is_none_or(|(a, b)| last_true - s > b - a)
    {
        best = Some((s, last_true));
    }
    best
}

/// Returns (x, y, w, h) of the detected document, or None if nothing stands out.
pub fn detect(img: &DynamicImage, p: CropParams) -> Option<(u32, u32, u32, u32)> {
    let g = img.to_luma8();
    let (w, h) = g.dimensions();
    if w < 16 || h < 16 {
        return None;
    }
    let (wu, hu) = (w as usize, h as usize);
    let px = g.as_raw();
    // Backing plate: right border (documents are left-aligned). Fall back to the
    // darker of left/right if the right border looks like paper (full-width docs).
    let band = (w / 100).max(3) as usize;
    let strip = |x0: usize| {
        let mut s = Vec::new();
        for y in (0..hu).step_by(3) {
            for x in x0..x0 + band {
                s.push(px[y * wu + x]);
            }
        }
        median(s)
    };
    let right = strip(wu - band);
    let left = strip(0);
    let bg = right.min(left) as i16;
    let thr = bg + p.threshold as i16;
    log::debug!("crop: backing luma right={right} left={left} -> threshold {thr}");

    let mut col = vec![0u32; wu];
    for y in 0..hu {
        let row = &px[y * wu..(y + 1) * wu];
        for (x, &v) in row.iter().enumerate() {
            if v as i16 > thr {
                col[x] += 1;
            }
        }
    }
    let col_flags: Vec<bool> = col
        .iter()
        .map(|&c| c as f32 >= p.min_fraction * h as f32)
        .collect();
    let (x0, x1) = widest_run(&col_flags, (w as usize / 200).max(2))?;

    let span = (x1 - x0 + 1) as f32;
    let row_flags: Vec<bool> = (0..hu)
        .map(|y| {
            let n = px[y * wu + x0..=y * wu + x1]
                .iter()
                .filter(|&&v| v as i16 > thr)
                .count();
            n as f32 >= p.min_fraction * span
        })
        .collect();
    let y0 = row_flags.iter().position(|&f| f)?;
    let y1 = row_flags.iter().rposition(|&f| f)?;

    let x0 = (x0 as u32).saturating_sub(p.margin);
    let y0 = (y0 as u32).saturating_sub(p.margin);
    let x1 = (x1 as u32 + p.margin).min(w - 1);
    let y1 = (y1 as u32 + p.margin).min(h - 1);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some((x0, y0, x1 - x0 + 1, y1 - y0 + 1))
}

pub fn auto_crop(img: DynamicImage, p: CropParams) -> DynamicImage {
    match detect(&img, p) {
        Some((x, y, w, h)) if (w, h) != (img.width(), img.height()) => {
            log::info!(
                "auto-crop: {}x{} -> {}x{} at ({},{})",
                img.width(),
                img.height(),
                w,
                h,
                x,
                y
            );
            img.crop_imm(x, y, w, h)
        }
        _ => {
            log::info!("auto-crop: no smaller document found, keeping full image");
            img
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{GrayImage, Luma};

    fn receipt() -> GrayImage {
        // Dark backing, left-aligned white receipt with text, plus thin sensor streaks.
        let mut g = GrayImage::from_pixel(1000, 600, Luma([30]));
        for y in 0..500 {
            for x in 0..240 {
                let text = (y / 6) % 3 == 0 && (x / 4) % 2 == 0;
                g.put_pixel(x, y, Luma([if text { 20 } else { 235 }]));
            }
        }
        for y in 0..600 {
            g.put_pixel(100, y, Luma([25])); // dark streak through the paper
            g.put_pixel(700, y, Luma([90])); // bright streak in the background
        }
        g
    }

    #[test]
    fn finds_left_aligned_receipt() {
        let (x, y, w, h) = detect(
            &DynamicImage::ImageLuma8(receipt()),
            CropParams {
                margin: 0,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!((x, y), (0, 0));
        assert!((238..=242).contains(&w), "w={w}");
        assert!((498..=502).contains(&h), "h={h}");
    }

    #[test]
    fn widest_run_skips_isolated_columns() {
        let f = [
            false, true, false, false, false, true, true, true, false, true, true, false,
        ];
        assert_eq!(widest_run(&f, 1), Some((5, 10)));
    }
}
