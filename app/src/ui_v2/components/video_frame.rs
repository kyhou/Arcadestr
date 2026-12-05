//! Still frames taken from trailers, for posters.
//!
//! A trailer without a poster gets one automatically: a frame from a fixed
//! point in the video, chosen from the media item's id so every view and
//! every visit shows the same image, before and after upload. The frame is
//! read through a canvas, which works only for video served with CORS
//! (Blossom servers must send it, the desktop's staged-media protocol does)
//! or local `blob:` and `data:` previews; anything else falls back to the
//! static placeholder.

use std::cell::RefCell;
use std::collections::HashMap;

use leptos::prelude::*;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{spawn_local, JsFuture};

/// Widest poster captured; larger frames are scaled down.
pub const MAX_POSTER_WIDTH: u32 = 1280;
/// How long one automatic capture may take before giving up.
const CAPTURE_TIMEOUT_MS: u32 = 8_000;
/// Captured frames kept for the session.
const CACHE_CAPACITY: usize = 32;

#[wasm_bindgen(inline_js = r#"
function encodeCanvas(canvas) {
  for (const type of ["image/webp", "image/jpeg"]) {
    const url = canvas.toDataURL(type, 0.85);
    if (url.startsWith("data:" + type + ";")) return url;
  }
  return null;
}

function drawFrame(video, maxWidth) {
  const width = video.videoWidth;
  const height = video.videoHeight;
  if (!width || !height || video.readyState < 2) return null;
  const scale = Math.min(1, maxWidth / width);
  const canvas = document.createElement("canvas");
  canvas.width = Math.max(1, Math.round(width * scale));
  canvas.height = Math.max(1, Math.round(height * scale));
  const context = canvas.getContext("2d");
  if (!context) return null;
  context.drawImage(video, 0, 0, canvas.width, canvas.height);
  // Throws a SecurityError when the video was served without CORS.
  return encodeCanvas(canvas);
}

export function arcadestrCaptureElementFrame(video, maxWidth) {
  try {
    return drawFrame(video, maxWidth);
  } catch (error) {
    return null;
  }
}

export function arcadestrCaptureVideoFrame(url, fraction, maxWidth, timeoutMs) {
  return new Promise((resolve) => {
    const video = document.createElement("video");
    let done = false;
    const finish = (value) => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      video.removeAttribute("src");
      try { video.load(); } catch (error) {}
      resolve(value);
    };
    const capture = () => {
      try { finish(drawFrame(video, maxWidth)); } catch (error) { finish(null); }
    };
    const timer = setTimeout(() => finish(null), timeoutMs);
    video.crossOrigin = "anonymous";
    video.muted = true;
    video.playsInline = true;
    video.preload = "auto";
    video.addEventListener("error", () => finish(null));
    video.addEventListener("loadedmetadata", () => {
      const duration = video.duration;
      const target = Number.isFinite(duration) && duration > 0
        ? Math.min(duration * fraction, Math.max(0, duration - 0.1))
        : 0;
      if (target > 0) {
        video.addEventListener("seeked", () => {
          if (video.readyState >= 2) capture();
          else video.addEventListener("loadeddata", capture, { once: true });
        }, { once: true });
        video.currentTime = target;
      } else if (video.readyState >= 2) {
        capture();
      } else {
        video.addEventListener("loadeddata", capture, { once: true });
      }
    });
    video.src = url;
  });
}
"#)]
extern "C" {
    #[wasm_bindgen(js_name = arcadestrCaptureVideoFrame)]
    fn capture_video_frame_js(
        url: &str,
        fraction: f64,
        max_width: u32,
        timeout_ms: u32,
    ) -> js_sys::Promise;

    #[wasm_bindgen(js_name = arcadestrCaptureElementFrame)]
    fn capture_element_frame_js(video: &JsValue, max_width: u32) -> JsValue;
}

/// Where in a video its automatic poster comes from, as a fraction of its
/// length: always between 10% and 40%, past a typical fade-in, and the same
/// for the same video every time.
pub fn frame_fraction(seed: &str) -> f64 {
    // FNV-1a: stable across builds and platforms, unlike the std hasher.
    let hash = seed.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    0.10 + (hash % 3_001) as f64 / 10_000.0
}

/// Whether a frame can be read from this address at all.
pub fn frame_readable(url: &str) -> bool {
    let url = url.trim();
    url.starts_with("https://")
        || url.starts_with("http://")
        || url.starts_with("blob:")
        || url.starts_with("data:video/")
        // A video staged on this device, played by the desktop.
        || url.starts_with("arcadestr-media://")
}

/// The image type and base64 payload of a captured frame's data URL. Only
/// the still-image types a poster may use are accepted.
pub fn image_data_url_parts(data_url: &str) -> Option<(&str, &str)> {
    let rest = data_url.strip_prefix("data:")?;
    let (mime, payload) = rest.split_once(";base64,")?;
    (matches!(mime, "image/webp" | "image/jpeg" | "image/png") && !payload.is_empty())
        .then_some((mime, payload))
}

thread_local! {
    static FRAMES: RefCell<HashMap<String, Option<String>>> = RefCell::new(HashMap::new());
    /// Posters waiting on a capture already running, by video URL.
    static WAITING: RefCell<HashMap<String, Vec<RwSignal<Option<String>>>>> =
        RefCell::new(HashMap::new());
}

fn cached(url: &str) -> Option<Option<String>> {
    FRAMES.with(|frames| frames.borrow().get(url).cloned())
}

fn remember(url: &str, frame: Option<String>) {
    FRAMES.with(|frames| {
        let mut frames = frames.borrow_mut();
        if frames.len() >= CACHE_CAPACITY && !frames.contains_key(url) {
            frames.clear();
        }
        frames.insert(url.to_string(), frame);
    });
}

/// The automatic poster of the video at `url`, as an image data URL. `None`
/// when no frame can be read; that answer is remembered too, so a video
/// without CORS isn't loaded again on every view.
pub async fn auto_poster_frame(url: &str, seed: &str) -> Option<String> {
    if !frame_readable(url) {
        return None;
    }
    let key = cache_key(url, seed);
    if let Some(frame) = cached(&key) {
        return frame;
    }
    let promise = capture_video_frame_js(
        url,
        frame_fraction(seed),
        MAX_POSTER_WIDTH,
        CAPTURE_TIMEOUT_MS,
    );
    let frame = JsFuture::from(promise)
        .await
        .ok()
        .and_then(|value| value.as_string())
        .filter(|frame| image_data_url_parts(frame).is_some());
    remember(&key, frame.clone());
    frame
}

/// Cache key of one video at one frame point.
fn cache_key(url: &str, seed: &str) -> String {
    format!("{seed}\n{url}")
}

/// The automatic poster of a video, filled in when the capture finishes.
/// Stays `None` for videos whose frames can't be read. Views of the same
/// video while its capture runs share that one capture.
///
/// `seed` picks the frame point; the media item's id keeps it the same
/// whether the video plays from this device or from its hosted copy.
pub fn use_auto_poster(url: String, seed: String) -> RwSignal<Option<String>> {
    let key = cache_key(&url, &seed);
    let poster = RwSignal::new(cached(&key).flatten());
    if poster.get_untracked().is_some() || !frame_readable(&url) || cached(&key).is_some() {
        return poster;
    }
    let first = WAITING.with(|waiting| {
        let mut waiting = waiting.borrow_mut();
        let waiters = waiting.entry(key.clone()).or_default();
        waiters.push(poster);
        waiters.len() == 1
    });
    if first {
        spawn_local(async move {
            let frame = auto_poster_frame(&url, &seed).await;
            let waiters = WAITING
                .with(|waiting| waiting.borrow_mut().remove(&key))
                .unwrap_or_default();
            if let Some(frame) = frame {
                for waiter in waiters {
                    let _ = waiter.try_set(Some(frame.clone()));
                }
            }
        });
    }
    poster
}

/// The frame a `<video>` element is showing now, as an image data URL.
pub fn capture_current_frame(video: &JsValue) -> Option<String> {
    capture_element_frame_js(video, MAX_POSTER_WIDTH)
        .as_string()
        .filter(|frame| image_data_url_parts(frame).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_automatic_frame_is_fixed_per_video_and_past_the_intro() {
        let urls = [
            "",
            "https://cdn.example.org/trailer.mp4",
            "https://cdn.example.org/other.webm",
            "blob:http://localhost/1234",
        ];
        for url in urls {
            let fraction = frame_fraction(url);
            assert!((0.10..=0.40).contains(&fraction), "{url}: {fraction}");
            assert_eq!(fraction, frame_fraction(url));
        }
        assert_ne!(frame_fraction(urls[1]), frame_fraction(urls[2]));
    }

    #[test]
    fn frames_are_read_only_from_addresses_a_video_element_can_load() {
        assert!(frame_readable("https://cdn.example.org/trailer.mp4"));
        assert!(frame_readable("blob:http://localhost/1234"));
        assert!(frame_readable("arcadestr-media://localhost/staged/1234"));
        assert!(frame_readable(
            "http://arcadestr-media.localhost/staged/1234"
        ));
        assert!(!frame_readable(""));
        assert!(!frame_readable("arcadestr-pending:abc"));
        assert!(!frame_readable("javascript:alert(1)"));
    }

    #[test]
    fn only_still_image_data_urls_are_frames() {
        assert_eq!(
            image_data_url_parts("data:image/webp;base64,UklGRg=="),
            Some(("image/webp", "UklGRg=="))
        );
        assert_eq!(
            image_data_url_parts("data:image/jpeg;base64,/9j/"),
            Some(("image/jpeg", "/9j/"))
        );
        assert_eq!(
            image_data_url_parts("data:image/svg+xml;base64,PHN2Zz4="),
            None
        );
        assert_eq!(image_data_url_parts("data:image/png;base64,"), None);
        assert_eq!(image_data_url_parts("data:,"), None);
        assert_eq!(image_data_url_parts("https://cdn.example.org/a.png"), None);
    }
}
