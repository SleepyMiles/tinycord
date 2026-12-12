//! Profile pictures and server icons, fetched small (64 px) from Discord's
//! CDN only for what we actually draw (voice members, ping authors, the
//! server and DM lists), kept as tiny RGBA images: ~16 KB each, a few
//! hundred KB at most.

use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

/// A decoded picture: straight (not premultiplied) RGBA, at most 64x64.
pub struct Pic {
    pub w: usize,
    pub h: usize,
    pub rgba: Vec<u8>,
}

/// What a picture belongs to.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Kind {
    User,
    Server,
}

#[derive(Default)]
struct Cache {
    /// Picture hash per user / server (None = no picture of their own).
    hashes: HashMap<(Kind, u64), Option<String>>,
    pics: HashMap<(Kind, u64), Arc<Pic>>,
    /// Being fetched (or failed: not retried this session).
    asked: HashSet<(Kind, u64)>,
}

static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
/// Goes up each time a picture arrives (so lists know to repaint).
static ARRIVED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Changes whenever a new picture has arrived.
pub fn generation() -> u64 {
    ARRIVED.load(std::sync::atomic::Ordering::Relaxed)
}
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
    set(Kind::User, uid, hash);
}

/// Remember a server's icon hash (from GUILD_CREATE / READY).
pub fn set_server_hash(gid: u64, hash: Option<&str>) {
    set(Kind::Server, gid, hash);
}

fn set(kind: Kind, id: u64, hash: Option<&str>) {
    let mut c = cache().lock();
    let hash = hash.filter(|h| !h.is_empty()).map(String::from);
    let key = (kind, id);
    if c.hashes.get(&key).is_some_and(|old| *old != hash) {
        c.pics.remove(&key);
        c.asked.remove(&key);
    }
    c.hashes.insert(key, hash);
}

/// A user's picture if we have it; otherwise start fetching it (once) and
/// return None for now. Redraws happen when it arrives.
pub fn get(uid: u64) -> Option<Arc<Pic>> {
    get_kind(Kind::User, uid)
}

/// A server's icon (None if it has none: draw its initial instead).
pub fn server(gid: u64) -> Option<Arc<Pic>> {
    get_kind(Kind::Server, gid)
}

fn get_kind(kind: Kind, id: u64) -> Option<Arc<Pic>> {
    let key = (kind, id);
    let mut c = cache().lock();
    if let Some(p) = c.pics.get(&key) {
        return Some(p.clone());
    }
    if id == 0 || c.asked.contains(&key) {
        return None;
    }
    // Only fetch once we know whether there is a picture.
    let hash = c.hashes.get(&key)?.clone();
    let url = match (kind, hash) {
        (Kind::User, Some(h)) => format!("https://cdn.discordapp.com/avatars/{id}/{h}.png?size=64"),
        (Kind::User, None) => format!("https://cdn.discordapp.com/embed/avatars/{}.png", (id >> 22) % 6),
        (Kind::Server, Some(h)) => format!("https://cdn.discordapp.com/icons/{id}/{h}.png?size=64"),
        (Kind::Server, None) => return None,
    };
    let rt = RT.get()?;
    if c.pics.len() > 300 {
        c.pics.clear(); // never grows past a few MB
    }
    c.asked.insert(key);
    rt.spawn(async move {
        match fetch(&url).await {
            Ok(p) => {
                cache().lock().pics.insert(key, Arc::new(p));
                ARRIVED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                crate::state::changed();
            }
            Err(e) => tracing::info!("picture for {id} not loaded: {e}"),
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
