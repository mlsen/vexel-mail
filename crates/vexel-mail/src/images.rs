//! Safe on-demand remote image loader & decoder (PNG / JPEG / GIF / WebP) for the reader pane.
//!
//! Remote images are only fetched from public addresses (a mail must not make the client
//! probe the local network or `localhost`, redirects included), by a small worker pool that
//! drops requests of mails no longer shown, into a cache bounded by decoded size.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::IpAddr;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use ureq::http::Uri;
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};

use crate::waker::Waker;

const MAX_IMAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_IMAGE_DIM: u32 = 2400;
/// Decoded RGBA kept in memory; images of the open mail are never evicted.
const CACHE_BUDGET_BYTES: usize = 96 * 1024 * 1024;
const MAX_CACHED_IMAGES: usize = 512;
const FETCH_WORKERS: usize = 4;
/// Whole request, connect to last byte.
const FETCH_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    /// The last downscaled copy `(w, h, rgba)`, so drawing does not resample every frame.
    scaled: RefCell<Option<(u32, u32, Vec<u8>)>>,
}

impl DecodedImage {
    pub fn new(width: u32, height: u32, rgba: Vec<u8>) -> Self {
        Self {
            width,
            height,
            rgba,
            scaled: RefCell::new(None),
        }
    }

    /// Calls `f` with the image's RGBA at `w`×`h` (at most its own size), resampled once.
    pub fn with_scaled<R>(&self, w: u32, h: u32, f: impl FnOnce(&[u8]) -> R) -> R {
        if w >= self.width || h >= self.height || w == 0 || h == 0 {
            return f(&self.rgba);
        }
        let mut cached = self.scaled.borrow_mut();
        if !matches!(&*cached, Some((cw, ch, _)) if *cw == w && *ch == h) {
            *cached = Some((
                w,
                h,
                box_downscale(&self.rgba, self.width, self.height, w, h),
            ));
        }
        f(cached
            .as_ref()
            .map(|(_, _, px)| px.as_slice())
            .unwrap_or(&[]))
    }

    fn byte_size(&self) -> usize {
        self.rgba.len()
            + self
                .scaled
                .borrow()
                .as_ref()
                .map_or(0, |(_, _, px)| px.len())
    }
}

/// Area-average downscale of straight-alpha RGBA (premultiplied while averaging).
fn box_downscale(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    let (sw, sh, dw, dh) = (sw as usize, sh as usize, dw as usize, dh as usize);
    let mut out = vec![0u8; dw * dh * 4];
    for dy in 0..dh {
        let y0 = dy * sh / dh;
        let y1 = ((dy + 1) * sh / dh).clamp(y0 + 1, sh);
        for dx in 0..dw {
            let x0 = dx * sw / dw;
            let x1 = ((dx + 1) * sw / dw).clamp(x0 + 1, sw);
            let (mut r, mut g, mut b, mut a, mut n) = (0u64, 0u64, 0u64, 0u64, 0u64);
            for y in y0..y1 {
                let row = &src[(y * sw + x0) * 4..(y * sw + x1) * 4];
                for &[pr, pg, pb, pa] in row.as_chunks::<4>().0 {
                    let pa = u64::from(pa);
                    r += u64::from(pr) * pa;
                    g += u64::from(pg) * pa;
                    b += u64::from(pb) * pa;
                    a += pa;
                    n += 1;
                }
            }
            let o = (dy * dw + dx) * 4;
            if let (Some(r), Some(g), Some(b)) =
                (r.checked_div(a), g.checked_div(a), b.checked_div(a))
            {
                out[o] = r as u8;
                out[o + 1] = g as u8;
                out[o + 2] = b as u8;
                out[o + 3] = (a / n.max(1)) as u8;
            }
        }
    }
    out
}

#[derive(Debug, Clone)]
pub enum ImageEntry {
    Loading,
    Ready(DecodedImage),
    Failed,
}

struct Slot {
    entry: ImageEntry,
    last_used: Cell<u64>,
}

/// Work shared with the fetch threads.
#[derive(Default)]
struct Jobs {
    queue: VecDeque<String>,
    waker: Option<Waker>,
}

pub struct RemoteImageCache {
    entries: HashMap<String, Slot>,
    clock: Cell<u64>,
    jobs: Arc<(Mutex<Jobs>, Condvar)>,
    workers_started: bool,
    tx: Sender<(String, Option<DecodedImage>)>,
    rx: Receiver<(String, Option<DecodedImage>)>,
}

impl RemoteImageCache {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            entries: HashMap::new(),
            clock: Cell::new(0),
            jobs: Arc::default(),
            workers_started: false,
            tx,
            rx,
        }
    }

    pub fn get(&self, url: &str) -> Option<&ImageEntry> {
        let slot = self.entries.get(url)?;
        let now = self.clock.get() + 1;
        self.clock.set(now);
        slot.last_used.set(now);
        Some(&slot.entry)
    }

    /// Requests the images of the mail being shown: queued downloads for other mails are
    /// dropped (they are fetched again if that mail is opened again), new URLs are queued.
    pub fn request_for_message(&mut self, urls: &[String], waker: Option<Waker>) {
        let wanted: HashSet<&str> = urls.iter().map(String::as_str).collect();
        let dropped: Vec<String> = {
            let (lock, _) = &*self.jobs;
            let mut jobs = lock.lock().unwrap_or_else(|e| e.into_inner());
            let (keep, drop): (VecDeque<String>, VecDeque<String>) = jobs
                .queue
                .drain(..)
                .partition(|u| wanted.contains(u.as_str()));
            jobs.queue = keep;
            drop.into()
        };
        for url in dropped {
            self.entries.remove(&url);
        }
        for url in urls {
            self.request(url, waker.clone());
        }
    }

    /// Queues downloading & decoding `url` unless it is cached or on its way.
    fn request(&mut self, url: &str, waker: Option<Waker>) {
        if self.entries.contains_key(url) {
            return;
        }
        let low = url.to_ascii_lowercase();
        if !low.starts_with("https://") && !low.starts_with("http://") {
            self.insert(url.to_string(), ImageEntry::Failed);
            return;
        }
        self.insert(url.to_string(), ImageEntry::Loading);
        self.start_workers();
        let (lock, cvar) = &*self.jobs;
        let mut jobs = lock.lock().unwrap_or_else(|e| e.into_inner());
        jobs.queue.push_back(url.to_string());
        if waker.is_some() {
            jobs.waker = waker;
        }
        cvar.notify_one();
    }

    fn start_workers(&mut self) {
        if self.workers_started {
            return;
        }
        self.workers_started = true;
        for _ in 0..FETCH_WORKERS {
            let jobs = Arc::clone(&self.jobs);
            let tx = self.tx.clone();
            std::thread::spawn(move || loop {
                let (url, waker) = {
                    let (lock, cvar) = &*jobs;
                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        if let Some(url) = guard.queue.pop_front() {
                            break (url, guard.waker.clone());
                        }
                        guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
                    }
                };
                // A decoder panicking on a hostile image must not take the worker with it:
                // four such images would end remote images for the session.
                let decoded = std::panic::catch_unwind(|| fetch_and_decode(&url)).unwrap_or(None);
                if tx.send((url, decoded)).is_err() {
                    return;
                }
                if let Some(w) = waker {
                    w.wake();
                }
            });
        }
    }

    /// Drains finished downloads into the cache; returns their URLs. Images in `keep` (the
    /// open mail's) are never evicted, so a mail with many images cannot refetch in a loop.
    pub fn poll(&mut self, keep: &[String]) -> Vec<String> {
        let mut done = Vec::new();
        while let Ok((url, decoded)) = self.rx.try_recv() {
            // Dropped meanwhile (another mail opened): not wanted anymore.
            if !self.entries.contains_key(&url) {
                continue;
            }
            let entry = match decoded {
                Some(img) => ImageEntry::Ready(img),
                None => ImageEntry::Failed,
            };
            self.insert(url.clone(), entry);
            done.push(url);
        }
        if !done.is_empty() {
            self.evict(keep);
        }
        done
    }

    fn insert(&mut self, url: String, entry: ImageEntry) {
        let now = self.clock.get() + 1;
        self.clock.set(now);
        self.entries.insert(
            url,
            Slot {
                entry,
                last_used: Cell::new(now),
            },
        );
    }

    fn bytes(&self) -> usize {
        self.entries
            .values()
            .map(|s| match &s.entry {
                ImageEntry::Ready(img) => img.byte_size(),
                _ => 0,
            })
            .sum()
    }

    /// Least recently drawn first, over budget or count; never in-flight or kept images.
    fn evict(&mut self, keep: &[String]) {
        let keep: HashSet<&str> = keep.iter().map(String::as_str).collect();
        let mut bytes = self.bytes();
        let mut candidates: Vec<(u64, String, usize)> = self
            .entries
            .iter()
            .filter(|(url, s)| {
                !keep.contains(url.as_str()) && !matches!(s.entry, ImageEntry::Loading)
            })
            .map(|(url, s)| {
                let size = match &s.entry {
                    ImageEntry::Ready(img) => img.byte_size(),
                    _ => 0,
                };
                (s.last_used.get(), url.clone(), size)
            })
            .collect();
        candidates.sort_unstable_by_key(|(used, _, _)| *used);
        for (_, url, size) in candidates {
            if bytes <= CACHE_BUDGET_BYTES && self.entries.len() <= MAX_CACHED_IMAGES {
                break;
            }
            self.entries.remove(&url);
            bytes -= size;
        }
    }
}

/// Resolves only to public unicast addresses, for the host of every request and redirect.
#[derive(Debug)]
struct PublicOnly;

impl Resolver for PublicOnly {
    fn resolve(
        &self,
        uri: &Uri,
        config: &ureq::config::Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let all = DefaultResolver::default().resolve(uri, config, timeout)?;
        let mut public = self.empty();
        for addr in all.iter().filter(|a| is_public_ip(a.ip())) {
            public.push(*addr);
        }
        if public.is_empty() {
            return Err(ureq::Error::Io(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "remote images are only loaded from public addresses",
            )));
        }
        Ok(public)
    }
}

pub(crate) fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || o[0] == 0
                || (o[0] == 100 && (o[1] & 0xC0) == 64) // carrier-grade NAT
                || (o[0] == 192 && o[1] == 0 && o[2] == 0) // IETF protocol assignments
                || (o[0] == 198 && (o[1] & 0xFE) == 18) // benchmarking
                || o[0] >= 240)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_ip(IpAddr::V4(v4));
            }
            let seg = v6.segments();
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg[0] & 0xFE00) == 0xFC00 // unique local
                || (seg[0] & 0xFFC0) == 0xFE80 // link-local
                || (seg[0] == 0x2001 && seg[1] == 0x0DB8) // documentation
                || (seg[0] == 0x0064 && seg[1] == 0xFF9B)) // NAT64 to anything, incl. private
        }
    }
}

/// An agent that only connects to public addresses. No proxy from the environment: the
/// resolver would then check the proxy, not the image's host.
fn image_agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .tls_config(vexel_mail_core::http::tls_config())
        .proxy(None)
        .timeout_global(Some(FETCH_TIMEOUT))
        .timeout_connect(Some(Duration::from_secs(5)))
        .max_redirects(3)
        .user_agent("VEXEL-Mail/0.1")
        .build();
    ureq::Agent::with_parts(config, DefaultConnector::new(), PublicOnly)
}

fn fetch_and_decode(url: &str) -> Option<DecodedImage> {
    let bytes = image_agent()
        .get(url)
        .call()
        .ok()?
        .into_body()
        .into_with_config()
        .limit(MAX_IMAGE_BYTES as u64)
        .read_to_vec()
        .ok()?;
    if bytes.is_empty() {
        return None;
    }
    decode_image_bytes(&bytes)
}

pub fn decode_image_bytes(bytes: &[u8]) -> Option<DecodedImage> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        decode_png(bytes)
    } else if bytes.starts_with(&[0xFF, 0xD8]) {
        decode_jpeg(bytes)
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        decode_gif(bytes)
    } else if bytes.len() > 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        decode_webp(bytes)
    } else {
        None
    }
}

fn dims_ok(w: u32, h: u32) -> bool {
    w > 0 && h > 0 && w <= MAX_IMAGE_DIM && h <= MAX_IMAGE_DIM
}

fn decode_png(bytes: &[u8]) -> Option<DecodedImage> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let info = reader.info();
    if !dims_ok(info.width, info.height) {
        return None;
    }
    let mut buf = vec![0u8; reader.output_buffer_size()?];
    let out_info = reader.next_frame(&mut buf).ok()?;
    let raw = &buf[..out_info.buffer_size()];
    let rgba = match out_info.color_type {
        png::ColorType::Rgba => raw.to_vec(),
        png::ColorType::Rgb => rgb_to_rgba(raw),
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
    Some(DecodedImage::new(out_info.width, out_info.height, rgba))
}

fn rgb_to_rgba(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() / 3 * 4);
    for &[r, g, b] in raw.as_chunks::<3>().0 {
        out.extend_from_slice(&[r, g, b, 255]);
    }
    out
}

fn decode_jpeg(bytes: &[u8]) -> Option<DecodedImage> {
    use zune_jpeg::zune_core::colorspace::ColorSpace;
    use zune_jpeg::zune_core::options::DecoderOptions;

    let opts = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGBA);
    let mut decoder = zune_jpeg::JpegDecoder::new_with_options(std::io::Cursor::new(bytes), opts);
    decoder.decode_headers().ok()?;
    let (w, h) = decoder.dimensions()?;
    let (w, h) = (w as u32, h as u32);
    if !dims_ok(w, h) {
        return None;
    }
    let rgba = decoder.decode().ok()?;
    if rgba.len() != (w * h * 4) as usize {
        return None;
    }
    Some(DecodedImage::new(w, h, rgba))
}

/// The first frame of a GIF (animations stand still), placed on the logical screen.
fn decode_gif(bytes: &[u8]) -> Option<DecodedImage> {
    let mut opts = gif::DecodeOptions::new();
    opts.set_color_output(gif::ColorOutput::RGBA);
    let mut decoder = opts.read_info(bytes).ok()?;
    let (w, h) = (u32::from(decoder.width()), u32::from(decoder.height()));
    if !dims_ok(w, h) {
        return None;
    }
    let frame = decoder.read_next_frame().ok()??;
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    let (fw, fh) = (usize::from(frame.width), usize::from(frame.height));
    let (left, top) = (usize::from(frame.left), usize::from(frame.top));
    for y in 0..fh {
        let ty = top + y;
        if ty >= h as usize {
            break;
        }
        let cols = fw.min((w as usize).saturating_sub(left));
        if cols == 0 {
            // The frame lies beside the logical screen: nothing of it is visible.
            break;
        }
        let src = frame.buffer.get(y * fw * 4..(y * fw + cols) * 4)?;
        let dst = (ty * w as usize + left) * 4;
        rgba[dst..dst + cols * 4].copy_from_slice(src);
    }
    Some(DecodedImage::new(w, h, rgba))
}

fn decode_webp(bytes: &[u8]) -> Option<DecodedImage> {
    let mut decoder = image_webp::WebPDecoder::new(std::io::Cursor::new(bytes)).ok()?;
    let (w, h) = decoder.dimensions();
    if !dims_ok(w, h) {
        return None;
    }
    let mut buf = vec![0u8; decoder.output_buffer_size()?];
    decoder.read_image(&mut buf).ok()?;
    let rgba = if decoder.has_alpha() {
        buf
    } else {
        rgb_to_rgba(&buf)
    };
    (rgba.len() == (w * h * 4) as usize).then(|| DecodedImage::new(w, h, rgba))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_jpeg_to_rgba() {
        let img = decode_image_bytes(include_bytes!("testdata/red-3x2.jpg")).expect("decodes");
        assert_eq!((img.width, img.height), (3, 2));
        assert_eq!(img.rgba.len(), 3 * 2 * 4);
        for px in img.rgba.chunks(4) {
            assert!(
                px[0] > 240 && px[1] < 16 && px[2] < 16 && px[3] == 255,
                "{px:?}"
            );
        }
    }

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

    #[test]
    fn decodes_the_first_gif_frame() {
        let mut buf = Vec::new();
        {
            let mut enc = gif::Encoder::new(&mut buf, 2, 1, &[255, 0, 0, 0, 0, 255]).unwrap();
            let frame = gif::Frame {
                width: 2,
                height: 1,
                buffer: std::borrow::Cow::Borrowed(&[0, 1]),
                ..gif::Frame::default()
            };
            enc.write_frame(&frame).unwrap();
        }
        let img = decode_image_bytes(&buf).expect("valid gif");
        assert_eq!((img.width, img.height), (2, 1));
        assert_eq!(&img.rgba[..8], &[255, 0, 0, 255, 0, 0, 255, 255]);
    }

    #[test]
    fn a_gif_frame_outside_the_screen_does_not_panic() {
        let gif_with_frame_at = |left: u16, top: u16| {
            let mut buf = Vec::new();
            {
                let mut enc = gif::Encoder::new(&mut buf, 2, 1, &[255, 0, 0, 0, 0, 255]).unwrap();
                let frame = gif::Frame {
                    left,
                    top,
                    width: 2,
                    height: 1,
                    buffer: std::borrow::Cow::Borrowed(&[0, 1]),
                    ..gif::Frame::default()
                };
                enc.write_frame(&frame).unwrap();
            }
            buf
        };
        // Right of the screen (this used to index past the pixel buffer), below it, and
        // half on it.
        for (left, top) in [(5, 0), (0, 3), (1, 0)] {
            let img = decode_image_bytes(&gif_with_frame_at(left, top)).expect("first frame");
            assert_eq!((img.width, img.height), (2, 1));
            assert_eq!(img.rgba.len(), 8);
        }
    }

    #[test]
    fn only_public_addresses_are_fetched_from() {
        for blocked in [
            "127.0.0.1",
            "10.1.2.3",
            "192.168.0.10",
            "172.16.5.5",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "fe80::1",
            "fd00::1",
            "::ffff:127.0.0.1",
        ] {
            assert!(!is_public_ip(blocked.parse().unwrap()), "{blocked}");
        }
        for open in ["93.184.216.34", "2606:2800:220:1::1"] {
            assert!(is_public_ip(open.parse().unwrap()), "{open}");
        }
        let err = image_agent()
            .get("http://127.0.0.1:9/a.png")
            .call()
            .unwrap_err();
        assert!(
            matches!(&err, ureq::Error::Io(e) if e.kind() == std::io::ErrorKind::PermissionDenied),
            "{err}"
        );
    }

    #[test]
    fn downscaled_copies_are_cached() {
        let img = DecodedImage::new(4, 2, vec![200; 4 * 2 * 4]);
        let len = img.with_scaled(2, 1, |px| px.len());
        assert_eq!(len, 2 * 4);
        assert!(img.scaled.borrow().is_some());
        assert_eq!(img.with_scaled(4, 2, |px| px.len()), 32);
    }

    #[test]
    fn images_of_the_open_mail_are_not_evicted() {
        let mut cache = RemoteImageCache::new();
        let big = || ImageEntry::Ready(DecodedImage::new(2400, 2400, vec![0; 2400 * 2400 * 4]));
        let urls: Vec<String> = (0..6).map(|i| format!("https://x/{i}.png")).collect();
        for u in &urls {
            cache.insert(u.clone(), big());
        }
        cache.evict(&urls[3..]);
        assert!(cache.bytes() <= CACHE_BUDGET_BYTES);
        for u in &urls[3..] {
            assert!(cache.get(u).is_some(), "{u} is shown and must stay");
        }
        assert!(
            cache.get(&urls[0]).is_none(),
            "least recently used goes first"
        );
    }
}
