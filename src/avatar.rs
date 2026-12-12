//! Profile pictures, fetched small (64 px) from Discord's CDN only for the
//! people we actually draw (voice members, ping authors), kept as tiny RGBA
//! images: ~16 KB each, a few hundred KB at most.

use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

/// A decoded picture: straight (not premultiplied) RGBA, at most 64x64.
pub struct Pic {
    pub w: usize,
    pub h: usize,
    pub rgba: Vec<u8>,
}

#[derive(Default)]
struct Cache {
    /// Avatar hash per user (None = they use a default avatar).
    hashes: HashMap<u64, Option<String>>,
    pics: HashMap<u64, Arc<Pic>>,
    /// Being fetched (or failed: not retried this session).
    asked: HashSet<u64>,
}

static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
static RT: OnceLock<tokio::runtime::Handle> = OnceLock::new();

fn cache() -> &'static Mutex<Cache> {
    CACHE.get_or_init(|| Mutex::new(Cache::default()))
}

/// The network thread's runtime, used for the downloads.
pub fn set_runtime(h: tokio::runtime::Handle) {
    let _ = RT.set(h);
}

/// Remember a user's avatar hash (from READY / member objects). A new hash
/// drops the old picture so the new one is fetched.
pub fn set_hash(uid: u64, hash: Option<&str>) {
    let mut c = cache().lock();
    let hash = hash.filter(|h| !h.is_empty()).map(String::from);
    if c.hashes.get(&uid).is_some_and(|old| *old != hash) {
        c.pics.remove(&uid);
        c.asked.remove(&uid);
    }
    c.hashes.insert(uid, hash);
}

/// The picture if we have it; otherwise start fetching it (once) and return
/// None for now. Redraws happen when it arrives.
pub fn get(uid: u64) -> Option<Arc<Pic>> {
    let mut c = cache().lock();
    if let Some(p) = c.pics.get(&uid) {
        return Some(p.clone());
    }
    if uid == 0 || c.asked.contains(&uid) {
        return None;
    }
    // Only fetch once we know whether they have an avatar.
    let hash = c.hashes.get(&uid)?.clone();
    let rt = RT.get()?;
    if c.pics.len() > 200 {
        c.pics.clear(); // never grows past a few MB
    }
    c.asked.insert(uid);
    let url = match hash {
        Some(h) => format!("https://cdn.discordapp.com/avatars/{uid}/{h}.png?size=64"),
        None => format!("https://cdn.discordapp.com/embed/avatars/{}.png", (uid >> 22) % 6),
    };
    rt.spawn(async move {
        match fetch(&url).await {
            Ok(p) => {
                cache().lock().pics.insert(uid, Arc::new(p));
                crate::state::changed();
            }
            Err(e) => tracing::info!("avatar for {uid} not loaded: {e}"),
        }
    });
    None
}

async fn fetch(url: &str) -> Result<Pic, String> {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    let client = CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent(concat!("tinycord/", env!("CARGO_PKG_VERSION")))
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .unwrap_or_default()
    });
    let resp = client.get(url).send().await.map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
    if bytes.len() > 2_000_000 {
        return Err("too big".into());
    }
    decode_png(&bytes)
}

/// PNG -> RGBA, shrunk (box filter) to at most 64x64.
pub fn decode_png(bytes: &[u8]) -> Result<Pic, String> {
    let mut dec = png::Decoder::new(std::io::Cursor::new(bytes));
    dec.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = dec.read_info().map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).map_err(|e| e.to_string())?;
    let (w, h) = (info.width as usize, info.height as usize);
    if w == 0 || h == 0 || w > 4096 || h > 4096 {
        return Err("bad size".into());
    }
    let ch = match info.color_type {
        png::ColorType::Rgba => 4,
        png::ColorType::Rgb => 3,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Grayscale => 1,
        other => return Err(format!("colour type {other:?}")),
    };
    let px = |x: usize, y: usize| -> [u8; 4] {
        let p = &buf[y * info.line_size + x * ch..];
        match ch {
            4 => [p[0], p[1], p[2], p[3]],
            3 => [p[0], p[1], p[2], 255],
            2 => [p[0], p[0], p[0], p[1]],
            _ => [p[0], p[0], p[0], 255],
        }
    };
    let step = w.max(h).div_ceil(64);
    let (ow, oh) = (w / step, h / step);
    let mut rgba = Vec::with_capacity(ow * oh * 4);
    for oy in 0..oh {
        for ox in 0..ow {
            let mut acc = [0u32; 4];
            for y in oy * step..oy * step + step {
                for x in ox * step..ox * step + step {
                    let p = px(x, y);
                    // Average colour weighted by alpha (no dark fringes).
                    let a = p[3] as u32;
                    acc[0] += p[0] as u32 * a;
                    acc[1] += p[1] as u32 * a;
                    acc[2] += p[2] as u32 * a;
                    acc[3] += a;
                }
            }
            let n = (step * step) as u32;
            let a = acc[3].max(1);
            rgba.extend_from_slice(&[(acc[0] / a) as u8, (acc[1] / a) as u8, (acc[2] / a) as u8, (acc[3] / n) as u8]);
        }
    }
    Ok(Pic { w: ow, h: oh, rgba })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 128x128 PNG made here, decoded and shrunk to 64x64.
    #[test]
    fn decodes_and_shrinks() {
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, 128, 128);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            let mut w = enc.write_header().unwrap();
            let data: Vec<u8> = (0..128 * 128).flat_map(|i| [(i % 128) as u8 * 2, 100, 200]).collect();
            w.write_image_data(&data).unwrap();
        }
        let p = decode_png(&out).unwrap();
        assert_eq!((p.w, p.h), (64, 64));
        assert_eq!(&p.rgba[4..8], &[5, 100, 200, 255]); // pixels 2,3 averaged: (4+6)/2
    }
}
