//! Writing scanned pages to disk (PNG / JPEG / TIFF per page, or one multi-page PDF).

use anyhow::{Context, Result, bail};
use image::{DynamicImage, ImageFormat, codecs::jpeg::JpegEncoder};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum OutFormat {
    Png,
    Jpg,
    Tiff,
    Pdf,
}

impl OutFormat {
    pub fn from_path(p: &Path) -> Option<Self> {
        match p.extension()?.to_str()?.to_ascii_lowercase().as_str() {
            "png" => Some(Self::Png),
            "jpg" | "jpeg" => Some(Self::Jpg),
            "tif" | "tiff" => Some(Self::Tiff),
            "pdf" => Some(Self::Pdf),
            _ => None,
        }
    }
    fn ext(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpg => "jpg",
            Self::Tiff => "tiff",
            Self::Pdf => "pdf",
        }
    }
}

/// A finished page plus the resolution it was scanned at.
pub struct Page {
    pub image: DynamicImage,
    pub dpi: u32,
}

fn encode_jpeg(img: &DynamicImage, quality: u8) -> Result<(Vec<u8>, &'static str, u8)> {
    let mut buf = Vec::new();
    let mut enc = JpegEncoder::new_with_quality(&mut buf, quality);
    match img {
        DynamicImage::ImageLuma8(g) => {
            enc.encode_image(g)?;
            Ok((buf, "/DeviceGray", 1))
        }
        other if !other.color().has_color() => {
            enc.encode_image(&other.to_luma8())?;
            Ok((buf, "/DeviceGray", 1))
        }
        other => {
            enc.encode_image(&other.to_rgb8())?;
            Ok((buf, "/DeviceRGB", 3))
        }
    }
}

/// A page that is already JPEG encoded.
pub struct JpegPage {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub gray: bool,
    pub dpi: u32,
    /// Clockwise rotation for display: 0, 90, 180 or 270.
    pub rotation: u16,
}

impl JpegPage {
    pub fn encode(p: &Page, quality: u8) -> Result<Self> {
        let (jpeg, cs, _) = encode_jpeg(&p.image, quality)?;
        Ok(JpegPage {
            jpeg,
            width: p.image.width(),
            height: p.image.height(),
            gray: cs == "/DeviceGray",
            dpi: p.dpi,
            rotation: 0,
        })
    }
}

pub fn write_pdf(path: &Path, pages: &[Page], quality: u8) -> Result<()> {
    let pages = pages
        .iter()
        .map(|p| JpegPage::encode(p, quality))
        .collect::<Result<Vec<_>>>()?;
    std::fs::write(path, pdf_bytes(&pages)).with_context(|| format!("creating {}", path.display()))
}

/// Minimal PDF writer: one page per image, each JPEG embedded unchanged (DCTDecode)
/// and scaled to its physical size.
pub fn pdf_bytes(pages: &[JpegPage]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    let mut offsets: Vec<usize> = Vec::new();
    out.extend_from_slice(b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n");
    let n = pages.len();
    // Object numbering: 1 catalog, 2 pages, then per page: page, contents, image.
    let page_obj = |i: usize| 3 + i * 3;
    let obj = |out: &mut Vec<u8>, offsets: &mut Vec<usize>, body: &[u8]| {
        offsets.push(out.len());
        let id = offsets.len();
        out.extend_from_slice(format!("{id} 0 obj\n").as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    };
    obj(&mut out, &mut offsets, b"<< /Type /Catalog /Pages 2 0 R >>");
    let kids: Vec<String> = (0..n).map(|i| format!("{} 0 R", page_obj(i))).collect();
    obj(
        &mut out,
        &mut offsets,
        format!("<< /Type /Pages /Kids [{}] /Count {n} >>", kids.join(" ")).as_bytes(),
    );
    for (i, p) in pages.iter().enumerate() {
        let cs = if p.gray { "/DeviceGray" } else { "/DeviceRGB" };
        let (w, h) = (p.width, p.height);
        let dpi = p.dpi.max(1) as f64;
        let (pw, ph) = (w as f64 * 72.0 / dpi, h as f64 * 72.0 / dpi);
        let (pid, cid, iid) = (page_obj(i), page_obj(i) + 1, page_obj(i) + 2);
        let rotate = match p.rotation % 360 {
            0 => String::new(),
            r => format!(" /Rotate {r}"),
        };
        obj(&mut out, &mut offsets, format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {pw:.2} {ph:.2}]{rotate} /Contents {cid} 0 R /Resources << /XObject << /Im0 {iid} 0 R >> >> >>"
        ).as_bytes());
        debug_assert_eq!(offsets.len(), pid);
        let content = format!("q {pw:.2} 0 0 {ph:.2} 0 0 cm /Im0 Do Q");
        obj(
            &mut out,
            &mut offsets,
            format!(
                "<< /Length {} >>\nstream\n{content}\nendstream",
                content.len()
            )
            .as_bytes(),
        );
        let mut body = format!(
            "<< /Type /XObject /Subtype /Image /Width {w} /Height {h} /ColorSpace {cs} /BitsPerComponent 8 /Filter /DCTDecode /Length {} >>\nstream\n",
            p.jpeg.len()
        )
        .into_bytes();
        body.extend_from_slice(&p.jpeg);
        body.extend_from_slice(b"\nendstream");
        obj(&mut out, &mut offsets, &body);
    }
    let xref = out.len();
    out.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1).as_bytes(),
    );
    for o in &offsets {
        out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            offsets.len() + 1
        )
        .as_bytes(),
    );
    out
}

/// For single-image formats, page N>1 of "out.png" becomes "out-2.png" etc.
pub fn page_path(base: &Path, fmt: OutFormat, index: usize, total: usize) -> PathBuf {
    let stem = base.file_stem().and_then(|s| s.to_str()).unwrap_or("scan");
    let dir = base.parent().unwrap_or(Path::new(""));
    if total <= 1 {
        dir.join(format!("{stem}.{}", fmt.ext()))
    } else {
        dir.join(format!("{stem}-{}.{}", index + 1, fmt.ext()))
    }
}

pub fn save(base: &Path, fmt: OutFormat, pages: &[Page], jpeg_quality: u8) -> Result<Vec<PathBuf>> {
    if pages.is_empty() {
        bail!("no pages were scanned");
    }
    if fmt == OutFormat::Pdf {
        let p = base.with_extension("pdf");
        write_pdf(&p, pages, jpeg_quality)?;
        return Ok(vec![p]);
    }
    let mut written = Vec::new();
    for (i, page) in pages.iter().enumerate() {
        let p = page_path(base, fmt, i, pages.len());
        match fmt {
            OutFormat::Jpg => {
                let (jpeg, _, _) = encode_jpeg(&page.image, jpeg_quality)?;
                std::fs::write(&p, jpeg)?;
            }
            OutFormat::Png => page.image.save_with_format(&p, ImageFormat::Png)?,
            OutFormat::Tiff => page.image.save_with_format(&p, ImageFormat::Tiff)?,
            OutFormat::Pdf => unreachable!(),
        }
        written.push(p);
    }
    Ok(written)
}
