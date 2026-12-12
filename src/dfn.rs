//! "AI noise removal": DeepFilterNet 3 (vendor/deep_filter, MIT/Apache),
//! the closest free thing to Discord's Krisp.
//!
//! - Nothing is loaded unless it's switched on. Switching it off drops the
//!   link, the worker thread ends and the model's memory (~28 MB) is freed.
//! - The 8 MB model isn't in tinycord.exe: it's downloaded once to
//!   %APPDATA%\tinycord and must match a fixed SHA-256 before it's used.
//! - It runs on its own thread with a 20 ms cushion, so a slow frame never
//!   stalls the sound card's capture callback.

use df::tract::{DfParams, DfTract, RuntimeParams};
use ndarray::Array2;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::Arc;

/// One 10 ms frame at 48 kHz (DeepFilterNet's hop, and our mic frame).
pub const HOP: usize = 480;

const MODEL_URL: &str = "https://github.com/Rikorose/DeepFilterNet/raw/v0.5.6/models/DeepFilterNet3_onnx.tar.gz";
const MODEL_SHA256: &str = "c94d91f70911001c946e0fabb4aa9adc37045f45a03b56008cb0c8244cb63616";
const MODEL_FILE: &str = "DeepFilterNet3_onnx.tar.gz";

type Frame = Box<[f32; HOP]>;

/// The mic side of the worker. Drop it to switch AI noise removal off.
pub struct Link {
    tx: SyncSender<Frame>,
    rx: Receiver<Frame>,
    ready: Arc<AtomicBool>,
    /// Cleaned frames waiting for us (to catch up after a hiccup).
    waiting: Arc<AtomicUsize>,
    primed: bool,
}

impl Link {
    /// Start loading (downloading the model the first time). Until
    /// `ready()`, the caller keeps using its normal noise removal.
    pub fn start() -> Link {
        let (tx, in_rx) = sync_channel::<Frame>(8);
        let (out_tx, rx) = sync_channel::<Frame>(8);
        let ready = Arc::new(AtomicBool::new(false));
        let waiting = Arc::new(AtomicUsize::new(0));
        let (r2, w2) = (ready.clone(), waiting.clone());
        let _ = std::thread::Builder::new().name("dfn".into()).spawn(move || worker(in_rx, out_tx, r2, w2));
        Link { tx, rx, ready, waiting, primed: false }
    }

    pub fn ready(&self) -> bool {
        self.ready.load(Ordering::Relaxed)
    }

    /// Feed one frame (-1..1). Returns the cleaned frame from 20 ms ago, or
    /// None while filling up / if the worker ran late (play silence then).
    pub fn process(&mut self, frame: &[f32; HOP]) -> Option<Frame> {
        if !self.primed {
            for _ in 0..2 {
                let _ = self.tx.try_send(Box::new([0.0; HOP]));
            }
            self.primed = true;
        }
        let _ = self.tx.try_send(Box::new(*frame));
        let mut out = self.rx.try_recv().ok();
        if out.is_some() {
            self.waiting.fetch_sub(1, Ordering::Relaxed);
        }
        // Fell behind after a hiccup: skip a frame to keep the delay short.
        if self.waiting.load(Ordering::Relaxed) > 2 {
            if let Ok(newer) = self.rx.try_recv() {
                self.waiting.fetch_sub(1, Ordering::Relaxed);
                out = Some(newer);
            }
        }
        out
    }
}

fn worker(rx: Receiver<Frame>, tx: SyncSender<Frame>, ready: Arc<AtomicBool>, waiting: Arc<AtomicUsize>) {
    let mut model = match load() {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!("AI noise removal unavailable: {e}");
            crate::state::set_status(format!("AI noise removal unavailable: {e}"));
            return;
        }
    };
    ready.store(true, Ordering::Relaxed);
    tracing::info!("AI noise removal on");
    crate::state::set_status("AI noise removal on");
    let mut noisy = Array2::<f32>::zeros((1, HOP));
    let mut enh = Array2::<f32>::zeros((1, HOP));
    // Ends when the Link is dropped (switched off, or the mic closed).
    while let Ok(frame) = rx.recv() {
        for (d, s) in noisy.iter_mut().zip(frame.iter()) {
            *d = *s;
        }
        let mut out = Box::new([0.0f32; HOP]);
        match model.process(noisy.view(), enh.view_mut()) {
            Ok(_) => {
                for (d, s) in out.iter_mut().zip(enh.iter()) {
                    *d = *s;
                }
            }
            Err(_) => out.copy_from_slice(&frame[..]),
        }
        waiting.fetch_add(1, Ordering::Relaxed);
        if tx.send(out).is_err() {
            break;
        }
    }
    drop(model);
    release_freed_memory();
    tracing::info!("AI noise removal off (model freed)");
}

/// Hand memory we just freed back to Windows: without this the heap keeps
/// it reserved for us and tinycord stays big after switching off.
fn release_freed_memory() {
    #[cfg(any(windows, wincheck))]
    unsafe {
        use windows_sys::Win32::System::Memory::{GetProcessHeap, HeapCompact};
        HeapCompact(GetProcessHeap(), 0);
    }
}

/// The model from disk, downloading it the first time (or if the file
/// there isn't exactly the one we expect).
fn load() -> Result<DfTract, String> {
    let path = crate::store::dir().join(MODEL_FILE);
    let good = std::fs::read(&path).map(|b| sha256_hex(&b) == MODEL_SHA256).unwrap_or(false);
    if !good {
        crate::state::set_status("Downloading AI noise removal (8 MB, only once)...");
        let bytes = download()?;
        if sha256_hex(&bytes) != MODEL_SHA256 {
            return Err("the download didn't match (damaged or changed)".into());
        }
        let tmp = path.with_extension("part");
        std::fs::write(&tmp, &bytes).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
    }
    let params = DfParams::new(path).map_err(|e| e.to_string())?;
    DfTract::new(params, &RuntimeParams::default_with_ch(1)).map_err(|e| e.to_string())
}

fn download() -> Result<Vec<u8>, String> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
    rt.block_on(async {
        let client = reqwest::Client::builder()
            .user_agent(concat!("tinycord/", env!("CARGO_PKG_VERSION")))
            .timeout(std::time::Duration::from_secs(120))
            .build()
            .map_err(|e| e.to_string())?;
        let resp = client.get(MODEL_URL).send().await.map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("download failed: HTTP {}", resp.status()));
        }
        let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
        if bytes.len() > 20_000_000 {
            return Err("download too big".into());
        }
        Ok(bytes.to_vec())
    })
}

/// SHA-256 as lowercase hex, using Windows' own crypto (no extra crate).
#[cfg(any(windows, wincheck))]
fn sha256_hex(data: &[u8]) -> String {
    use windows_sys::Win32::Security::Cryptography::{
        BCryptCloseAlgorithmProvider, BCryptHash, BCryptOpenAlgorithmProvider, BCRYPT_SHA256_ALGORITHM,
    };
    let mut out = [0u8; 32];
    unsafe {
        let mut alg = std::ptr::null_mut();
        if BCryptOpenAlgorithmProvider(&mut alg, BCRYPT_SHA256_ALGORITHM, std::ptr::null(), 0) != 0 {
            return String::new();
        }
        let st = BCryptHash(alg, std::ptr::null(), 0, data.as_ptr(), data.len() as u32, out.as_mut_ptr(), 32);
        BCryptCloseAlgorithmProvider(alg, 0);
        if st != 0 {
            return String::new();
        }
    }
    out.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// (working set, private memory) in MB.
    fn ram_mb() -> (f64, f64) {
        use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        unsafe {
            let mut c: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
            c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
            GetProcessMemoryInfo(GetCurrentProcess(), &mut c as *mut _ as *mut _, c.cb);
            (c.WorkingSetSize as f64 / 1048576.0, c.PrivateUsage as f64 / 1048576.0)
        }
    }

    /// Switch it on, clean a second of noise, switch it off: memory goes up
    /// while on and comes back down after. Needs the model (downloads it the
    /// first time), so run it by hand:
    /// `cargo test --release dfn::tests::on_off_memory -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn on_off_memory() {
        let before = ram_mb();
        let mut link = Link::start();
        let t = std::time::Instant::now();
        while !link.ready() {
            assert!(t.elapsed().as_secs() < 120, "model didn't load");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let mut seed = 1u32;
        let mut got = 0;
        for _ in 0..100 {
            let mut f = [0f32; HOP];
            for x in f.iter_mut() {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                *x = ((seed >> 9) as f32 / (1u32 << 23) as f32 - 0.5) * 0.05;
            }
            got += link.process(&f).is_some() as usize;
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let on = ram_mb();
        drop(link);
        std::thread::sleep(std::time::Duration::from_millis(500));
        let off = ram_mb();
        println!(
            "working set: before {:.1}, on {:.1}, off {:.1} MB | private: before {:.1}, on {:.1}, off {:.1} MB; {got}/100 frames back",
            before.0, on.0, off.0, before.1, on.1, off.1
        );
        assert!(got >= 95, "frames came back: {got}");
        assert!(off.1 < on.1 - 8.0, "memory freed when off");
    }

    #[test]
    fn sha256_known_value() {
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }
}
