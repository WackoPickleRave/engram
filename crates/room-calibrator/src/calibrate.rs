#[cfg(not(target_os = "linux"))]
use crate::state::CalibrationState;
#[cfg(not(target_os = "linux"))]
use anyhow::Result;
use std::path::Path;

#[derive(Debug, Clone)]
pub struct CalibrateOptions {
    pub ws_url: String,
    pub state_dir: std::path::PathBuf,
    pub timeout_secs: u64,
    pub preset: String,
}

#[cfg(not(target_os = "linux"))]
pub fn run_calibration(_opts: &CalibrateOptions) -> Result<CalibrationState> {
    anyhow::bail!("live calibration is only supported on Linux (Yandex Station 2)")
}

#[cfg(not(target_os = "linux"))]
pub fn cleanup_stale_lease(_state_dir: &Path) {}

#[cfg(target_os = "linux")]
pub fn cleanup_stale_lease(_state_dir: &Path) {
    let _ = std::fs::remove_file("/tmp/pulsar-calibration-pause");
}

#[cfg(target_os = "linux")]
pub use linux_impl::run_calibration;

#[cfg(target_os = "linux")]
mod linux_impl {
    use super::CalibrateOptions;
    use crate::dsp::{compute_auto_preamp_db, convert_bands, generate_bypass_config, RawBand, SAMPLE_RATE};
    use crate::state::{load_state, sync_configs, CalibrationState};
    use crate::ws;
    use anyhow::{anyhow, bail, Context, Result};
    use chrono::Utc;
    use std::ffi::{CStr, CString};
    use std::fs::{self, File, OpenOptions};
    use std::io::Write;
    use std::os::raw::{c_char, c_int, c_uint, c_void};
    use std::os::unix::io::AsRawFd;
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    const LOCK_PATH: &str = "/tmp/room-calibrator.lock";
    const PAUSE_LEASE_PATH: &str = "/tmp/pulsar-calibration-pause";
    const EVIL_LIB_PATH: &str = "/system/vendor/quasar/libs/libyandex_evil.so";
    const ALSA_LIB_PATH: &str = "libasound.so.2";
    const CHUNK_FRAMES: usize = 1536;
    const CAPTURE_CHANNELS: usize = 16;
    const MIC_MAP: [usize; 4] = [0, 2, 4, 7];
    const SPK_MAP: [usize; 2] = [8, 9];

    static ABORT_REQUESTED: AtomicBool = AtomicBool::new(false);
    static CAUGHT_SIGNAL: AtomicI32 = AtomicI32::new(0);

    extern "C" fn handle_signal(sig: c_int) {
        CAUGHT_SIGNAL.store(sig, Ordering::SeqCst);
        ABORT_REQUESTED.store(true, Ordering::SeqCst);
    }

    struct SignalGuard {
        prev_int: libc::sighandler_t,
        prev_term: libc::sighandler_t,
        prev_hup: libc::sighandler_t,
    }

    impl SignalGuard {
        fn install() -> Self {
            ABORT_REQUESTED.store(false, Ordering::SeqCst);
            CAUGHT_SIGNAL.store(0, Ordering::SeqCst);
            unsafe {
                let h = handle_signal as *const () as libc::sighandler_t;
                Self {
                    prev_int: libc::signal(libc::SIGINT, h),
                    prev_term: libc::signal(libc::SIGTERM, h),
                    prev_hup: libc::signal(libc::SIGHUP, h),
                }
            }
        }
    }

    impl Drop for SignalGuard {
        fn drop(&mut self) {
            unsafe {
                libc::signal(libc::SIGINT, self.prev_int);
                libc::signal(libc::SIGTERM, self.prev_term);
                libc::signal(libc::SIGHUP, self.prev_hup);
            }
            let sig = CAUGHT_SIGNAL.swap(0, Ordering::SeqCst);
            if sig != 0 {
                unsafe { libc::raise(sig) };
            }
        }
    }

    struct FileLock {
        _file: File,
    }

    impl FileLock {
        fn acquire(path: &str) -> Result<Self> {
            let file = OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(path)
                .with_context(|| format!("failed to open lock file {path}"))?;
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc != 0 {
                bail!("another calibration is already in progress ({path})");
            }
            Ok(Self { _file: file })
        }
    }

    struct CalibrationGuard {
        ws_url: String,
        prev_config_yaml: Option<String>,
        orig_volume: Option<u32>,
        committed: bool,
        stop_playback: Arc<AtomicBool>,
        playback_handle: Option<thread::JoinHandle<()>>,
        capture_child: Option<std::process::Child>,
    }

    impl Drop for CalibrationGuard {
        fn drop(&mut self) {
            if let Some(mut child) = self.capture_child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
            self.stop_playback.store(true, Ordering::SeqCst);
            if let Some(h) = self.playback_handle.take() {
                let _ = h.join();
            }
            if let Some(vol) = self.orig_volume {
                let _ = set_master_volume(vol);
            }
            if !self.committed {
                if let Some(ref yaml) = self.prev_config_yaml {
                    let _ = ws::set_config(&self.ws_url, yaml);
                }
            }
            let _ = fs::remove_file(PAUSE_LEASE_PATH);
        }
    }

    fn get_master_volume() -> Option<(u32, u32)> {
        let out = Command::new("amixer")
            .args(["-c", "0", "sget", "Master"])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            if let Some(idx) = line.find("Playback ") {
                let rest = &line[idx + "Playback ".len()..];
                let mut parts = rest.split_whitespace();
                if let (Some(val_s), Some(pct_s)) = (parts.next(), parts.next()) {
                    if let Ok(val) = val_s.parse::<u32>() {
                        let pct = pct_s
                            .trim_matches(|c| c == '[' || c == ']' || c == '%')
                            .parse::<u32>()
                            .unwrap_or(40);
                        return Some((val, pct));
                    }
                }
            }
        }
        None
    }

    fn set_master_volume(val: u32) -> Result<()> {
        let status = Command::new("amixer")
            .args(["-c", "0", "sset", "Master", &val.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .context("failed to run amixer")?;
        if !status.success() {
            bail!("amixer sset Master {val} failed");
        }
        Ok(())
    }

    fn find_pulsar_pids() -> Vec<i32> {
        let mut pids = Vec::new();
        let Ok(entries) = fs::read_dir("/proc") else {
            return pids;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(pid_str) = name.to_str() else { continue };
            let Ok(pid) = pid_str.parse::<i32>() else { continue };
            let comm_path = entry.path().join("comm");
            if let Ok(comm) = fs::read_to_string(&comm_path) {
                if comm.trim() == "pulsar" {
                    pids.push(pid);
                    continue;
                }
            }
            let cmd_path = entry.path().join("cmdline");
            if let Ok(cmd) = fs::read(&cmd_path) {
                if let Some(first) = cmd.split(|&b| b == 0).next() {
                    let s = String::from_utf8_lossy(first);
                    if s.ends_with("/pulsar") || s == "pulsar" {
                        pids.push(pid);
                    }
                }
            }
        }
        pids
    }

    fn write_pause_lease(ttl_secs: u64) -> Result<()> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let until = now + ttl_secs;
        let mut f = File::create(PAUSE_LEASE_PATH)?;
        writeln!(f, "{until}")?;
        f.sync_all()?;
        Ok(())
    }

    fn stop_pulsar_and_wait_hw02() -> Result<()> {
        let pids = find_pulsar_pids();
        for &pid in &pids {
            unsafe { libc::kill(pid, libc::SIGTERM) };
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if find_pulsar_pids().is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        let remaining = find_pulsar_pids();
        if !remaining.is_empty() {
            for &pid in &remaining {
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
            thread::sleep(Duration::from_millis(300));
        }
        // Confirm hw:0,2 capture is closed
        for _ in 0..20 {
            if let Ok(st) = fs::read_to_string("/proc/asound/card0/pcm2c/sub0/status") {
                if st.trim() == "closed" {
                    return Ok(());
                }
            }
            thread::sleep(Duration::from_millis(100));
        }
        Ok(())
    }

    fn wait_for_pulsar_up(timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if !find_pulsar_pids().is_empty() {
                return true;
            }
            thread::sleep(Duration::from_millis(200));
        }
        false
    }

    // ---- Dynamic FFI wrappers ----

    struct EvilLib {
        handle: *mut c_void,
        err_msg: unsafe extern "C" fn(*const c_void) -> *const c_char,
        se_create: unsafe extern "C" fn(*const c_char, *mut *mut c_void) -> *mut c_void,
        se_free: unsafe extern "C" fn(*mut c_void),
        se_start: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
        se_mic: unsafe extern "C" fn(c_int, *const f32, usize, *mut c_void) -> *mut c_void,
        se_spk: unsafe extern "C" fn(c_int, *const f32, usize, *mut c_void) -> *mut c_void,
        se_finish: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
        se_get_cfg: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void,
        se_get_rms: unsafe extern "C" fn(*mut f32, *mut f32, *mut c_void) -> *mut c_void,
        cfg_create: unsafe extern "C" fn(*mut *mut c_void) -> *mut c_void,
        cfg_free: unsafe extern "C" fn(*mut c_void),
        cfg_nbands: unsafe extern "C" fn(*const c_void) -> i32,
        cfg_band: unsafe extern "C" fn(
            c_int,
            *mut f32,
            *mut f32,
            *mut f32,
            *mut c_int,
            *const c_void,
        ) -> *mut c_void,
    }

    impl EvilLib {
        fn load() -> Result<Self> {
            let path = CString::new(EVIL_LIB_PATH)?;
            let handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW) };
            if handle.is_null() {
                let err = unsafe { CStr::from_ptr(libc::dlerror()).to_string_lossy() };
                bail!("dlopen({EVIL_LIB_PATH}) failed: {err}");
            }
            unsafe fn sym<T>(h: *mut c_void, name: &str) -> Result<T> {
                let c = CString::new(name)?;
                let p = libc::dlsym(h, c.as_ptr());
                if p.is_null() {
                    bail!("missing symbol {name} in libyandex_evil.so");
                }
                Ok(std::mem::transmute_copy(&p))
            }
            unsafe {
                Ok(Self {
                    handle,
                    err_msg: sym(handle, "YandexVqeC_Error_GetMessage")?,
                    se_create: sym(handle, "YandexVqeC_SmartEqualizer_Create")?,
                    se_free: sym(handle, "YandexVqeC_SmartEqualizer_Free")?,
                    se_start: sym(handle, "YandexVqeC_SmartEqualizer_OnChunkStart")?,
                    se_mic: sym(handle, "YandexVqeC_SmartEqualizer_OnMicReceived")?,
                    se_spk: sym(handle, "YandexVqeC_SmartEqualizer_OnSpeakerReceived")?,
                    se_finish: sym(handle, "YandexVqeC_SmartEqualizer_OnChunkFinish")?,
                    se_get_cfg: sym(handle, "YandexVqeC_SmartEqualizer_GetEqualizerConfig")?,
                    se_get_rms: sym(handle, "YandexVqeC_SmartEqualizer_GetMicAndFeedbackRms")?,
                    cfg_create: sym(handle, "YandexVqeC_EqualizerConfig_Create")?,
                    cfg_free: sym(handle, "YandexVqeC_EqualizerConfig_Free")?,
                    cfg_nbands: sym(handle, "YandexVqeC_EqualizerConfig_GetNBands")?,
                    cfg_band: sym(handle, "YandexVqeC_EqualizerConfig_GetBandConfig")?,
                })
            }
        }

        fn check(&self, err: *mut c_void, ctx: &str) -> Result<()> {
            if err.is_null() {
                return Ok(());
            }
            let msg = unsafe {
                let p = (self.err_msg)(err);
                if p.is_null() {
                    "(null)".to_string()
                } else {
                    CStr::from_ptr(p).to_string_lossy().into_owned()
                }
            };
            bail!("{ctx}: {msg}")
        }
    }

    impl Drop for EvilLib {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                unsafe { libc::dlclose(self.handle) };
            }
        }
    }

    #[derive(Clone, Copy)]
    struct AlsaApi {
        open: unsafe extern "C" fn(*mut *mut c_void, *const c_char, c_int, c_int) -> c_int,
        close: unsafe extern "C" fn(*mut c_void) -> c_int,
        set_params:
            unsafe extern "C" fn(*mut c_void, c_int, c_int, c_uint, c_uint, c_int, c_uint) -> c_int,
        #[allow(dead_code)]
        prepare: unsafe extern "C" fn(*mut c_void) -> c_int,
        recover: unsafe extern "C" fn(*mut c_void, c_int, c_int) -> c_int,
        writei: unsafe extern "C" fn(*mut c_void, *const c_void, usize) -> isize,
        #[allow(dead_code)]
        readi: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> isize,
        drain: unsafe extern "C" fn(*mut c_void) -> c_int,
    }

    impl AlsaApi {
        fn load() -> Result<Self> {
            let path = CString::new(ALSA_LIB_PATH)?;
            let handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) };
            if handle.is_null() {
                bail!("dlopen({ALSA_LIB_PATH}) failed");
            }
            unsafe fn sym<T>(h: *mut c_void, name: &str) -> Result<T> {
                let c = CString::new(name)?;
                let p = libc::dlsym(h, c.as_ptr());
                if p.is_null() {
                    bail!("missing symbol {name} in {ALSA_LIB_PATH}");
                }
                Ok(std::mem::transmute_copy(&p))
            }
            unsafe {
                Ok(Self {
                    open: sym(handle, "snd_pcm_open")?,
                    close: sym(handle, "snd_pcm_close")?,
                    set_params: sym(handle, "snd_pcm_set_params")?,
                    prepare: sym(handle, "snd_pcm_prepare")?,
                    recover: sym(handle, "snd_pcm_recover")?,
                    writei: sym(handle, "snd_pcm_writei")?,
                    readi: sym(handle, "snd_pcm_readi")?,
                    drain: sym(handle, "snd_pcm_drain")?,
                })
            }
        }
    }

    const SND_PCM_STREAM_PLAYBACK: c_int = 0;
    #[allow(dead_code)]
    const SND_PCM_STREAM_CAPTURE: c_int = 1;
    const SND_PCM_FORMAT_S16_LE: c_int = 2;
    const SND_PCM_ACCESS_RW_INTERLEAVED: c_int = 3;

    fn run_pink_noise_playback(alsa: AlsaApi, stop: Arc<AtomicBool>) {
        let dev = CString::new("default").unwrap();
        let mut pcm: *mut c_void = std::ptr::null_mut();
        let rc = unsafe { (alsa.open)(&mut pcm, dev.as_ptr(), SND_PCM_STREAM_PLAYBACK, 0) };
        if rc < 0 || pcm.is_null() {
            return;
        }
        let rc = unsafe {
            (alsa.set_params)(
                pcm,
                SND_PCM_FORMAT_S16_LE,
                SND_PCM_ACCESS_RW_INTERLEAVED,
                2,
                SAMPLE_RATE,
                1,
                100_000,
            )
        };
        if rc < 0 {
            unsafe { (alsa.close)(pcm) };
            return;
        }

        let frames = 1024usize;
        let mut buf = vec![0i16; frames * 2];
        let mut rng: u64 = 0x9e37_79b9_7f4a_7c15;
        let (mut b0, mut b1, mut b2, mut b3, mut b4, mut b5, mut b6) =
            (0.0f32, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
        let fade_samples = (SAMPLE_RATE / 5) as usize; // 200ms fade-in
        let mut sample_idx: usize = 0;

        while !stop.load(Ordering::Relaxed) {
            for i in 0..frames {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                let white = ((rng >> 40) as f32 / 8_388_608.0) - 1.0;
                b0 = 0.99886 * b0 + white * 0.0555179;
                b1 = 0.99332 * b1 + white * 0.0750759;
                b2 = 0.96900 * b2 + white * 0.153_852;
                b3 = 0.86650 * b3 + white * 0.3104856;
                b4 = 0.55000 * b4 + white * 0.5329522;
                b5 = -0.7616 * b5 - white * 0.0168980;
                let mut pink = (b0 + b1 + b2 + b3 + b4 + b5 + b6 + white * 0.5362) * 0.08;
                b6 = white * 0.115926;

                if sample_idx < fade_samples {
                    let t = sample_idx as f32 / fade_samples as f32;
                    let gain = 0.5 * (1.0 - (std::f32::consts::PI * t).cos());
                    pink *= gain;
                }
                sample_idx = sample_idx.saturating_add(1);
                let s = (pink * 32767.0).clamp(-32767.0, 32767.0) as i16;
                buf[i * 2] = s;
                buf[i * 2 + 1] = s;
            }
            let written = unsafe { (alsa.writei)(pcm, buf.as_ptr() as *const c_void, frames) };
            if written < 0 {
                unsafe { (alsa.recover)(pcm, written as c_int, 1) };
            }
        }
        unsafe {
            (alsa.drain)(pcm);
            (alsa.close)(pcm);
        }
    }

    pub fn run_calibration(opts: &CalibrateOptions) -> Result<CalibrationState> {
        let _sig_guard = SignalGuard::install();

        let _lock = FileLock::acquire(LOCK_PATH)?;
        let prev_state = load_state(&opts.state_dir).unwrap_or_default();
        let prev_yaml = ws::get_config(&opts.ws_url).ok();

        let stop_playback = Arc::new(AtomicBool::new(false));
        let mut guard = CalibrationGuard {
            ws_url: opts.ws_url.clone(),
            prev_config_yaml: prev_yaml,
            orig_volume: None,
            committed: false,
            stop_playback: stop_playback.clone(),
            playback_handle: None,
            capture_child: None,
        };

        // 1. Switch CamillaDSP to flat bypass before calibrating
        let bypass_yaml = generate_bypass_config();
        ws::set_config(&opts.ws_url, &bypass_yaml)
            .context("failed to switch CamillaDSP to bypass mode")?;

        // 2. Acquire Pulsar pause lease and stop Pulsar
        write_pause_lease(90)?;
        stop_pulsar_and_wait_hw02()?;

        // 3. Ensure comfortable calibration volume (~40% = 102) without touching EQ/DRC switches
        if let Some((orig_val, pct)) = get_master_volume() {
            if !(30..=65).contains(&pct) && set_master_volume(102).is_ok() {
                guard.orig_volume = Some(orig_val);
            }
        }

        // 4. Load libyandex_evil.so and libasound.so.2
        let evil = EvilLib::load()?;
        let alsa = AlsaApi::load()?;

        struct SmartEqGuard<'a> {
            evil: &'a EvilLib,
            ptr: *mut c_void,
        }
        impl Drop for SmartEqGuard<'_> {
            fn drop(&mut self) {
                if !self.ptr.is_null() {
                    unsafe { (self.evil.se_free)(self.ptr) };
                }
            }
        }
        struct EqCfgGuard<'a> {
            evil: &'a EvilLib,
            ptr: *mut c_void,
        }
        impl Drop for EqCfgGuard<'_> {
            fn drop(&mut self) {
                if !self.ptr.is_null() {
                    unsafe { (self.evil.cfg_free)(self.ptr) };
                }
            }
        }

        let preset_c = CString::new(opts.preset.as_str())?;
        let mut se_raw: *mut c_void = std::ptr::null_mut();
        evil.check(
            unsafe { (evil.se_create)(preset_c.as_ptr(), &mut se_raw) },
            "SmartEqualizer_Create",
        )?;
        let se_guard = SmartEqGuard { evil: &evil, ptr: se_raw };
        let se = se_guard.ptr;

        let mut cfg_raw: *mut c_void = std::ptr::null_mut();
        evil.check(
            unsafe { (evil.cfg_create)(&mut cfg_raw) },
            "EqualizerConfig_Create",
        )?;
        let cfg_guard = EqCfgGuard { evil: &evil, ptr: cfg_raw };
        let cfg = cfg_guard.ptr;

        // Open capture hw:0,2 (16ch, 48kHz, S16_LE) via arecord with hard -d timeout
        let duration_arg = (opts.timeout_secs + 2).to_string();
        let mut cap_child = Command::new("arecord")
            .args([
                "-D", "hw:0,2",
                "-f", "S16_LE",
                "-r", "48000",
                "-c", "16",
                "-t", "raw",
                "-d", &duration_arg,
                "-q",
            ])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .context("failed to spawn arecord on hw:0,2")?;
        let mut cap_stdout = cap_child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("missing arecord stdout"))?;
        guard.capture_child = Some(cap_child);

        // Start pink-noise playback thread
        let stop_clone = stop_playback.clone();
        guard.playback_handle = Some(thread::spawn(move || {
            run_pink_noise_playback(alsa, stop_clone);
        }));

        let start_time = Instant::now();
        let timeout = Duration::from_secs(opts.timeout_secs);
        let chunk_bytes = CHUNK_FRAMES * CAPTURE_CHANNELS * 2;
        let mut raw_bytes = vec![0u8; chunk_bytes];
        let mut raw_buf = vec![0i16; CHUNK_FRAMES * CAPTURE_CHANNELS];
        let mut mic_bufs = vec![vec![0.0f32; CHUNK_FRAMES]; 4];
        let mut spk_bufs = vec![vec![0.0f32; CHUNK_FRAMES]; 2];
        let scale = 1.0f32 / 32768.0f32;

        let mut converged_raw: Option<Vec<RawBand>> = None;
        let mut mic_rms = 0.0f32;
        let mut fb_rms = 0.0f32;
        let mut loop_err: Option<anyhow::Error> = None;

        use std::io::Read;
        while start_time.elapsed() < timeout {
            if ABORT_REQUESTED.load(Ordering::SeqCst) {
                loop_err = Some(anyhow!("calibration aborted by signal"));
                break;
            }
            if let Err(e) = cap_stdout.read_exact(&mut raw_bytes) {
                loop_err = Some(anyhow!("arecord capture read failed: {e}"));
                break;
            }
            for (idx, &chunk) in raw_bytes.as_chunks::<2>().0.iter().enumerate() {
                raw_buf[idx] = i16::from_le_bytes(chunk);
            }
            let n = CHUNK_FRAMES;

            for i in 0..n {
                let base = i * CAPTURE_CHANNELS;
                for m in 0..4 {
                    mic_bufs[m][i] = raw_buf[base + MIC_MAP[m]] as f32 * scale;
                }
                for s in 0..2 {
                    spk_bufs[s][i] = raw_buf[base + SPK_MAP[s]] as f32 * scale;
                }
            }

            if let Err(e) = evil.check(unsafe { (evil.se_start)(se) }, "OnChunkStart") {
                loop_err = Some(e);
                break;
            }
            for (m, mic_buf) in mic_bufs.iter().enumerate() {
                if let Err(e) = evil.check(
                    unsafe { (evil.se_mic)(m as c_int, mic_buf.as_ptr(), n, se) },
                    "OnMicReceived",
                ) {
                    loop_err = Some(e);
                    break;
                }
            }
            if loop_err.is_some() {
                break;
            }
            for (s, spk_buf) in spk_bufs.iter().enumerate() {
                if let Err(e) = evil.check(
                    unsafe { (evil.se_spk)(s as c_int, spk_buf.as_ptr(), n, se) },
                    "OnSpeakerReceived",
                ) {
                    loop_err = Some(e);
                    break;
                }
            }
            if loop_err.is_some() {
                break;
            }
            if let Err(e) = evil.check(unsafe { (evil.se_finish)(se) }, "OnChunkFinish") {
                loop_err = Some(e);
                break;
            }

            evil.check(
                unsafe { (evil.se_get_cfg)(cfg, se) },
                "GetEqualizerConfig",
            )?;
            let nb = unsafe { (evil.cfg_nbands)(cfg) };
            if nb > 0 {
                let _ = unsafe { (evil.se_get_rms)(&mut mic_rms, &mut fb_rms, se) };
                let mut raw_bands = Vec::with_capacity(nb as usize);
                for idx in 0..nb {
                    let (mut f_min, mut f_max, mut gain_db, mut ftype) = (0.0f32, 0.0f32, 0.0f32, -1);
                    evil.check(
                        unsafe {
                            (evil.cfg_band)(
                                idx,
                                &mut f_min,
                                &mut f_max,
                                &mut gain_db,
                                &mut ftype,
                                cfg,
                            )
                        },
                        "GetBandConfig",
                    )?;
                    raw_bands.push(RawBand {
                        min_freq_hz: f_min,
                        max_freq_hz: f_max,
                        gain_db,
                        filter_type: ftype,
                    });
                }
                converged_raw = Some(raw_bands);
                break;
            }
        }

        // Stop playback & capture immediately
        if let Some(mut child) = guard.capture_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        stop_playback.store(true, Ordering::SeqCst);
        if let Some(h) = guard.playback_handle.take() {
            let _ = h.join();
        }
        drop(cfg_guard);
        drop(se_guard);

        if let Some(e) = loop_err {
            return Err(e);
        }

        let raw_bands = converged_raw
            .ok_or_else(|| anyhow!("calibration timed out after {}s without convergence", opts.timeout_secs))?;

        if mic_rms < 1e-4 || fb_rms < 1e-4 {
            bail!("calibration signal too weak (mic_rms={mic_rms:.6}, fb_rms={fb_rms:.6})");
        }

        let bands = convert_bands(&raw_bands);
        if bands.is_empty() {
            bail!("no valid equalizer bands produced by SmartEqualizer");
        }

        let preamp_db = compute_auto_preamp_db(&bands, SAMPLE_RATE as f64);
        let convergence_sec = (start_time.elapsed().as_secs_f64() * 100.0).round() / 100.0;

        let new_state = CalibrationState {
            version: 1,
            preset: opts.preset.clone(),
            calibrated_at: Some(Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
            enabled: true,
            loudness_leveling: prev_state.effective_leveling(),
            preamp_db,
            mic_rms,
            fb_rms,
            convergence_sec,
            bands,
            last_error: None,
        };

        let active_yaml = sync_configs(&opts.state_dir, &new_state)?;
        if let Err(e) = ws::set_config(&opts.ws_url, &active_yaml) {
            // Rollback state.json/config.yml if CamillaDSP rejected the YAML
            let _ = sync_configs(&opts.state_dir, &prev_state);
            return Err(e.context("CamillaDSP rejected calibrated YAML"));
        }

        guard.committed = true;
        drop(guard);

        if !wait_for_pulsar_up(Duration::from_secs(5)) {
            eprintln!("warning: Pulsar did not come back up within 5s");
        }

        Ok(new_state)
    }
}
