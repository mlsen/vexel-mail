//! Safe on-demand remote image loader & decoder (PNG / JPEG) for the reader pane.

use std::collections::HashMap;
use std::io::Read;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;

use crate::waker::Waker;

const MAX_IMAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_IMAGE_DIM: u32 = 2400;
const MAX_CACHED_IMAGES: usize = 64;

#[derive(Debug, Clone)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[derive(Debug, Clone)]
pub enum ImageEntry {
    Loading,
    Ready(DecodedImage),
    Failed,
}

pub struct RemoteImageCache {
    entries: HashMap<String, ImageEntry>,
    order: Vec<String>,
    tx: Sender<(String, Option<DecodedImage>)>,
    rx: Receiver<(String, Option<DecodedImage>)>,
}

impl RemoteImageCache {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            entries: HashMap::new(),
            order: Vec::new(),
            tx,
            rx,
        }
    }

    pub fn get(&self, url: &str) -> Option<&ImageEntry> {
        self.entries.get(url)
    }

    /// Requests downloading & decoding `url` on a background thread if not yet cached.
    pub fn request(&mut self, url: &str, waker: Option<Waker>) {
        if self.entries.contains_key(url) {
            return;
        }
        let low = url.to_ascii_lowercase();
        if !low.starts_with("https://") && !low.starts_with("http://") {
            self.insert(url.to_string(), ImageEntry::Failed);
            return;
        }
        self.insert(url.to_string(), ImageEntry::Loading);
        let url_owned = url.to_string();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let decoded = fetch_and_decode(&url_owned);
            let _ = tx.send((url_owned, decoded));
            if let Some(w) = waker {
                w.wake();
            }
        });
    }

    /// Drains finished image downloads into the cache; returns true if anything changed.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        while let Ok((url, decoded)) = self.rx.try_recv() {
            let entry = match decoded {
                Some(img) => ImageEntry::Ready(img),
                None => ImageEntry::Failed,
            };
            self.insert(url, entry);
            changed = true;
        }
        changed
    }

    fn insert(&mut self, url: String, entry: ImageEntry) {
        if !self.entries.contains_key(&url) {
            if self.order.len() >= MAX_CACHED_IMAGES {
                if let Some(oldest) = self.order.first().cloned() {
                    self.order.remove(0);
                    self.entries.remove(&oldest);
                }
            }
            self.order.push(url.clone());
        }
        self.entries.insert(url, entry);
    }
}

fn fetch_and_decode(url: &str) -> Option<DecodedImage> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(5))
        .timeout_read(Duration::from_secs(8))
        .redirects(3)
        .build();
    let resp = agent
        .get(url)
        .set("User-Agent", "VEXEL-Mail/0.1")
        .call()
        .ok()?;
    let mut bytes = Vec::new();
    resp.into_reader()
        .take((MAX_IMAGE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.is_empty() || bytes.len() > MAX_IMAGE_BYTES {
        return None;
    }
    decode_image_bytes(&bytes)
}

pub fn decode_image_bytes(bytes: &[u8]) -> Option<DecodedImage> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        decode_png(bytes)
    } else if bytes.starts_with(&[0xFF, 0xD8]) {
        decode_jpeg(bytes)
    } else {
        None
    }
}

fn decode_png(bytes: &[u8]) -> Option<DecodedImage> {
    let mut decoder = png::Decoder::new(bytes);
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let info = reader.info();
    if info.width == 0
        || info.height == 0
        || info.width > MAX_IMAGE_DIM
        || info.height > MAX_IMAGE_DIM
    {
        return None;
    }
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let out_info = reader.next_frame(&mut buf).ok()?;
    let raw = &buf[..out_info.buffer_size()];
    let rgba = match out_info.color_type {
        png::ColorType::Rgba => raw.to_vec(),
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity((out_info.width * out_info.height * 4) as usize);
            for &[r, g, b] in raw.as_chunks::<3>().0 {
                out.extend_from_slice(&[r, g, b, 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity((out_info.width * out_info.height * 4) as usize);
            for &[g, a] in raw.as_chunks::<2>().0 {
                out.extend_from_slice(&[g, g, g, a]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity((out_info.width * out_info.height * 4) as usize);
            for &g in raw {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        png::ColorType::Indexed => return None,
    };
    Some(DecodedImage {
        width: out_info.width,
        height: out_info.height,
        rgba,
    })
}

fn decode_jpeg(bytes: &[u8]) -> Option<DecodedImage> {
    use zune_jpeg::zune_core::colorspace::ColorSpace;
    use zune_jpeg::zune_core::options::DecoderOptions;

    let opts = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGBA);
    let mut decoder = zune_jpeg::JpegDecoder::new_with_options(bytes, opts);
    decoder.decode_headers().ok()?;
    let (w, h) = decoder.dimensions()?;
    let (w, h) = (w as u32, h as u32);
    if w == 0 || h == 0 || w > MAX_IMAGE_DIM || h > MAX_IMAGE_DIM {
        return None;
    }
    let rgba = decoder.decode().ok()?;
    if rgba.len() != (w * h * 4) as usize {
        return None;
    }
    Some(DecodedImage {
        width: w,
        height: h,
        rgba,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_minimal_png_to_rgba() {
        let mut buf = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut buf, 2, 2);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            let mut w = enc.write_header().unwrap();
            w.write_image_data(&[255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255])
                .unwrap();
        }
        let img = decode_image_bytes(&buf).expect("valid png");
        assert_eq!((img.width, img.height), (2, 2));
        assert_eq!(img.rgba.len(), 16);
        assert_eq!(&img.rgba[0..4], &[255, 0, 0, 255]);
    }
}
