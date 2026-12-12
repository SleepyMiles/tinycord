//! "AI noise removal": DeepFilterNet 3 (vendor/deep_filter, MIT/Apache),
//! the closest free thing to Discord's Krisp.
//!
//! - Nothing is loaded unless it's switched on. Switching it off drops the
//!   model and hands its memory back to Windows.
//! - The 8 MB model isn't in tinycord.exe: it's downloaded once to
//!   %APPDATA%\tinycord and must match a fixed SHA-256 before it's used.
//! - It runs on the mic thread (not the sound card's capture callback), in
//!   step with the mic, frame by frame: nothing is skipped or zero-filled.

use df::tract::{DfParams, DfTract, RuntimeParams};
use ndarray::Array2;
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// One 10 ms frame at 48 kHz (DeepFilterNet's hop, and our mic frame).
pub const HOP: usize = 480;

/// How much noise may be taken away, at most (dB). Removing *everything*
/// (upstream's default, 100 dB) leaves voices hollow and "underwater"; a
/// little background left in keeps them natural, like Krisp does.
const ATTEN_LIMIT_DB: f32 = 22.0;

const MODEL_URL: &str = "https://github.com/Rikorose/DeepFilterNet/raw/v0.5.6/models/DeepFilterNet3_onnx.tar.gz";
const MODEL_SHA256: &str = "c94d91f70911001c946e0fabb4aa9adc37045f45a03b56008cb0c8244cb63616";
const MODEL_FILE: &str = "DeepFilterNet3_onnx.tar.gz";

/// AI noise removal, owned by the mic thread. Created when switched on: the
/// model file is fetched/checked in the background, then the model itself
/// is built on the mic thread (it can't move between threads). Dropping it
/// frees the model.
pub struct Ai {
    params: Arc<Mutex<Option<Result<DfParams, String>>>>,
    model: Option<DfTract>,
    noisy: Array2<f32>,
    enh: Array2<f32>,
}

impl Ai {
    /// Start getting the model ready. Until `ready()`, the caller keeps
    /// using its normal noise removal.
    pub fn start() -> Ai {
        let params = Arc::new(Mutex::new(None));
        let slot = params.clone();
        let _ = std::thread::Builder::new().name("dfn-load".into()).spawn(move || {
            let p = load_params();
            if let Err(e) = &p {
                tracing::warn!("AI noise removal unavailable: {e}");
                crate::state::set_status(format!("AI noise removal unavailable: {e}"));
            }
            *slot.lock() = Some(p);
        });
        Ai { params, model: None, noisy: Array2::zeros((1, HOP)), enh: Array2::zeros((1, HOP)) }
    }

    /// True once the model runs (builds it, ~0.3 s, the first time the
    /// file is ready).
    pub fn ready(&mut self) -> bool {
        if self.model.is_some() {
            return true;
        }
        let Some(Ok(params)) = self.params.lock().take() else { return false };
        let rp = RuntimeParams::default_with_ch(1).with_atten_lim(ATTEN_LIMIT_DB);
        match DfTract::new(params, &rp) {
            Ok(m) => {
                self.model = Some(m);
                tracing::info!("AI noise removal on");
                crate::state::set_status("AI noise removal on");
                true
            }
            Err(e) => {
                tracing::warn!("AI noise removal unavailable: {e}");
                crate::state::set_status(format!("AI noise removal unavailable: {e}"));
                false
            }
        }
    }

    /// Clean one frame (-1..1) in place, in step with the mic: nothing is
    /// skipped or replaced with silence. Returns false if not loaded yet.
    pub fn process(&mut self, frame: &mut [f32; HOP]) -> bool {
        let Some(model) = self.model.as_mut() else { return false };
        for (d, s) in self.noisy.iter_mut().zip(frame.iter()) {
            *d = *s;
        }
        if model.process(self.noisy.view(), self.enh.view_mut()).is_ok() {
            for (d, s) in frame.iter_mut().zip(self.enh.iter()) {
                *d = *s;
            }
        }
        true
    }
}

impl Drop for Ai {
    fn drop(&mut self) {
        if self.model.take().is_some() {
            release_freed_memory();
            tracing::info!("AI noise removal off (model freed)");
        }
    }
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

/// The model file from disk, downloading it the first time (or if the
/// file there isn't exactly the one we expect).
fn load_params() -> Result<DfParams, String> {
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
    DfParams::new(path).map_err(|e| e.to_string())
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

    /// Switch it on, clean a second of noise, switch it off: every frame
    /// is processed, memory goes up while on and comes back down after.
    /// Needs the model (downloads it the first time), so run it by hand:
    /// `cargo test --release dfn::tests::on_off_memory -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn on_off_memory() {
        let before = ram_mb();
        let mut ai = Ai::start();
        let t = std::time::Instant::now();
        while !ai.ready() {
            assert!(t.elapsed().as_secs() < 120, "model didn't load");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let mut seed = 1u32;
        let (mut done, mut noise_in, mut noise_out) = (0, 0f64, 0f64);
        for _ in 0..200 {
            let mut f = [0f32; HOP];
            for x in f.iter_mut() {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                *x = ((seed >> 9) as f32 / (1u32 << 23) as f32 - 0.5) * 0.05;
                noise_in += (*x as f64).powi(2);
            }
            done += ai.process(&mut f) as usize;
            noise_out += f.iter().map(|x| (*x as f64).powi(2)).sum::<f64>();
        }
        let on = ram_mb();
        drop(ai);
        let off = ram_mb();
        println!(
            "working set: before {:.1}, on {:.1}, off {:.1} MB | private: before {:.1}, on {:.1}, off {:.1} MB; {done}/200 frames; noise {:.1} dB lower",
            before.0, on.0, off.0, before.1, on.1, off.1,
            10.0 * (noise_in / noise_out.max(1e-12)).log10()
        );
        assert_eq!(done, 200, "every frame processed");
        assert!(off.1 < on.1 - 8.0, "memory freed when off");
    }

    #[test]
    fn sha256_known_value() {
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }
}
