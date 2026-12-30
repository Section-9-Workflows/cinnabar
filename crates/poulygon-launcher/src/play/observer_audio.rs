//! Bounded live effects capture. Existing game audio assets stay on the client.
use base64::Engine as _;
use client_audio::{AudioDevice, named_audio::CaptureMixer};
use std::{path::PathBuf, sync::{Arc, atomic::{AtomicBool, Ordering}}, time::{Duration, Instant, SystemTime, UNIX_EPOCH}};

pub struct Capture { stop: Arc<AtomicBool> }
impl Capture {
    pub fn open(device: &mut AudioDevice) -> anyhow::Result<Self> {
        let directory = PathBuf::from(std::env::var_os("POULYGON_OBSERVER_AUDIO_PATH")
            .ok_or_else(|| anyhow::anyhow!("Observer audio path absent"))?);
        std::fs::create_dir_all(&directory)?;
        let mixer = device.start_capture();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        std::thread::Builder::new().name("observer-effects".into()).spawn(move || {
            if let Err(error) = publish(mixer, directory, &stopped) { eprintln!("Observer effects stopped: {error}"); }
        })?;
        Ok(Self { stop })
    }
}
impl Drop for Capture { fn drop(&mut self) { self.stop.store(true, Ordering::Release); } }
fn stamp() -> f64 { SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64() }
fn publish(mut mixer: CaptureMixer, dir: PathBuf, stop: &AtomicBool) -> std::io::Result<()> {
    let epoch = format!("{}-{}", std::process::id(), stamp());
    let rate = client_audio::audio::OUTPUT_RATE;
    let mut deadline = Instant::now();
    let mut sequence = 0u64;
    while !stop.load(Ordering::Acquire) {
        let mut pcm = Vec::with_capacity(rate as usize * 4 / 10);
        for _ in 0..rate * 2 / 10 {
            let value = mixer.next().unwrap_or(0.);
            let value = if value.is_finite() { (value.clamp(-1.,1.) * 32767.) as i16 } else { 0 };
            pcm.extend_from_slice(&value.to_le_bytes());
        }
        sequence += 1;
        let frame = serde_json::json!({"epoch":epoch,"seq":sequence,"at":stamp(),
            "rate":rate,"channels":2,"pcm":base64::engine::general_purpose::STANDARD.encode(pcm)});
        let tmp = dir.join("next.json");
        std::fs::write(&tmp, serde_json::to_vec(&frame)?)?;
        std::fs::rename(&tmp, dir.join(format!("{}.json",sequence % 10)))?;
        std::fs::write(&tmp,serde_json::to_vec(&serde_json::json!({"epoch":epoch,"seq":sequence}))?)?;
        std::fs::rename(&tmp,dir.join("index.json"))?;
        deadline += Duration::from_millis(100);
        let now=Instant::now();
        if deadline > now { std::thread::sleep(deadline-now); }
        else { deadline=now; } // Never publish a catch-up burst after a scheduling delay.
    }
    Ok(())
}
