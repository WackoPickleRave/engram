# Phase 0 Technical Spike: ENGRAM Room Correction on Yandex Station 2

**Verdict: GO** (Stop-Gate Passed)

- **Base `main` SHA:** `f918d566d3176d867a9e0516c9832fd40226c546`
- **Branch:** `feat/station-room-correction`
- **Target Device:** Yandex Station 2 (`station-midi`, `aarch64` kernel `4.9.68`, `armhf` / `armv7` userland, `glibc 2.30`, 489 MB RAM)

---

## 1. Task 0.1 — Recovered C ABI of `/system/vendor/quasar/libs/libyandex_evil.so`

### 1.1 Which API `maind` Uses for `roomCorrection`

In `/system/vendor/quasar/quasar.cfg`:

```json
"equalizer_controller": {
  "roomCorrection": { "preset": "yandexmidi" },
  "roomCorrectionDefault": true,
  "type": "gstreamer"
}
```

Disassembly of `/system/vendor/quasar/maind` (`0x00ef3854`–`0x00ef4400`) and `/system/vendor/quasar/libs/libyandex_evil.so` (`0x001e4ef4`–`0x001e5d20`) confirms:

- For `"equalizer_controller": { "roomCorrection": { "preset": "yandexmidi" }, "type": "gstreamer" }`, `maind` uses the **`YandexVqeC_SmartEqualizer_*` + `YandexVqeC_EqualizerConfig_*`** API (`0x00ef3854`–`0x00ef4400`), NOT `YandexVqeC_RoomCorrection_*` (`0x01616000`–`0x01616450`).
- `YandexVqeC_SmartEqualizer_Create` accepts the preset string `"yandexmidi"` directly (not JSON) and outputs a 7-band parametric/shelf equalizer configuration via `YandexVqeC_SmartEqualizer_GetEqualizerConfig` that `maind` maps onto GStreamer `equalizer-nbands`.
- `YandexVqeC_RoomCorrection_*` (`Create`, `StartChunkAnalysis`, `AnalyzeMic`, `AnalyzeSpeaker`, `ProcessPlaybackAudioChunk`, `StopChunkAnalysis`, `RemoveEqualizationStream`, `Free`) is a separate streaming DSP API (`vqe::RoomCorrection::RoomCorrectionAnalyser`) that processes playback audio chunks in-library rather than emitting GStreamer equalizer bands.

### 1.2 Exact `armhf` (AAPCS-VFP) C Signatures

All `YandexVqeC_*` functions return `YandexVqeC_Error*` (`NULL` on success; non-null on error, readable via `YandexVqeC_Error_GetMessage(err)`), except `Free` (`void`) and `GetNBands` (`int32_t`).

```c
typedef struct YandexVqeC_Error YandexVqeC_Error;
typedef struct YandexVqeC_SmartEqualizer YandexVqeC_SmartEqualizer;
typedef struct YandexVqeC_EqualizerConfig YandexVqeC_EqualizerConfig;

const char* YandexVqeC_Error_GetMessage(const YandexVqeC_Error* err);

// SmartEqualizer lifecycle & processing
YandexVqeC_Error* YandexVqeC_SmartEqualizer_Create(
    const char* preset,                  // e.g. "yandexmidi"
    YandexVqeC_SmartEqualizer** out_handle
);
void YandexVqeC_SmartEqualizer_Free(YandexVqeC_SmartEqualizer* handle);

YandexVqeC_Error* YandexVqeC_SmartEqualizer_OnChunkStart(
    YandexVqeC_SmartEqualizer* handle
);

// NOTE: In libyandex_evil.so, handle is the 4th argument (r3)!
// channel_idx: 0..3 for raw_mic_0..raw_mic_3; samples normalized float [-1.0, 1.0)
YandexVqeC_Error* YandexVqeC_SmartEqualizer_OnMicReceived(
    int channel_idx,
    const float* samples,
    size_t n_samples,
    YandexVqeC_SmartEqualizer* handle
);

// channel_idx: 0..1 for raw_spk_0..raw_spk_1 (hardware feedback refs); normalized float [-1.0, 1.0)
YandexVqeC_Error* YandexVqeC_SmartEqualizer_OnSpeakerReceived(
    int channel_idx,
    const float* samples,
    size_t n_samples,
    YandexVqeC_SmartEqualizer* handle
);

YandexVqeC_Error* YandexVqeC_SmartEqualizer_OnChunkFinish(
    YandexVqeC_SmartEqualizer* handle
);

// Event-driven / edge-triggered: populates out_cfg when an update is ready;
// otherwise out_cfg remains empty (GetNBands returns -1).
YandexVqeC_Error* YandexVqeC_SmartEqualizer_GetEqualizerConfig(
    YandexVqeC_EqualizerConfig* out_cfg,
    YandexVqeC_SmartEqualizer* handle
);

YandexVqeC_Error* YandexVqeC_SmartEqualizer_SetUserEqualizerState(
    const YandexVqeC_EqualizerConfig* cfg,
    YandexVqeC_SmartEqualizer* handle
);

YandexVqeC_Error* YandexVqeC_SmartEqualizer_GetMicAndFeedbackRms(
    float* out_mic_rms,
    float* out_fb_rms,
    YandexVqeC_SmartEqualizer* handle
);

// out_str points into internal std::string owned by handle (valid until next ToString/Free)
YandexVqeC_Error* YandexVqeC_SmartEqualizer_ToString(
    const char** out_str,
    size_t* out_len,
    YandexVqeC_SmartEqualizer* handle
);

// EqualizerConfig
YandexVqeC_Error* YandexVqeC_EqualizerConfig_Create(
    YandexVqeC_EqualizerConfig** out_cfg
);
void YandexVqeC_EqualizerConfig_Free(YandexVqeC_EqualizerConfig* cfg);

// Returns -1 if EqualizerConfig is empty (std::optional not engaged), else number of bands (7)
int32_t YandexVqeC_EqualizerConfig_GetNBands(
    const YandexVqeC_EqualizerConfig* cfg
);
YandexVqeC_Error* YandexVqeC_EqualizerConfig_SetNBands(
    int32_t n_bands,
    YandexVqeC_EqualizerConfig* cfg
);

// Note: 6 arguments -> 5th & 6th passed on stack under AAPCS-VFP
YandexVqeC_Error* YandexVqeC_EqualizerConfig_GetBandConfig(
    int index,
    float* out_min_freq_hz,
    float* out_max_freq_hz,
    float* out_gain_db,
    int* out_filter_type,                // 0 = peak, 1 = low-shelf, 2 = high-shelf
    const YandexVqeC_EqualizerConfig* cfg
);

// Hard-float (s0, s1, s2)
YandexVqeC_Error* YandexVqeC_EqualizerConfig_SetBandConfig(
    int index,
    YandexVqeC_EqualizerConfig* cfg,
    float min_freq_hz,
    float max_freq_hz,
    float gain_db
);
```

### 1.3 Audio Format, Channel Mapping, Convergence & GStreamer Band Mapping

- **Sample rate / format:** `48000 Hz`, `S16_LE` converted to planar mono `float` via `sample * (1.0f / 32768.0f)` (`0x38000000` in `maind` at `0x00ef4110`).
- **Chunk size:** `1536` frames (`32 ms` at `48 kHz`, matching `chunk_frames 1536` in `/etc/asound.conf`).
- **Channel mapping (`hw:0,2`, 16 ch):**
  - Mics `raw_mic_0..3` -> channels `[0, 2, 4, 7]` (`OnMicReceived(0..3, ...)`)
  - Hardware feedback refs `raw_spk_0..1` -> channels `[8, 9]` (`OnSpeakerReceived(0..1, ...)`)
- **Convergence:** `SmartEqualizer` accumulates FFT frames (`framesAccumulated_`) and emits its first `EqualizerConfig` update after **~25.8–26.4 seconds** (`806–824` chunks of 1536 frames) of broadband audio. `GetEqualizerConfig` is edge-triggered: it returns `nbands = 7` on the update chunk and resets to `-1` until the next update (~26s later).
- **Band mapping (`maind` at `0x00ef3d60`):**
  - `center_freq_hz = 0.5 * (min_freq_hz + max_freq_hz)`
  - `bandwidth_hz = max_freq_hz - min_freq_hz`
  - `gain_db = gain_db`
  - `type`: `0 = peak`, `1 = low-shelf`, `2 = high-shelf` (mapped via `0x000f2e84` table in `libyandex_evil.so`).
  - For CamillaDSP `Biquad` (`Peaking` / `Lowshelf` / `Highshelf`), `Q = center_freq_hz / bandwidth_hz`.

### 1.4 Live Probe Output on Station 2 (`deploy/camilladsp/probe.c`)

Compiled with `arm-linux-gnueabihf-gcc` (`ubuntu:18.04`, max `GLIBC_2.4`), `Pulsar` paused/restored via `trap`:

```text
[UPDATE at chunk 824, 26.37s] mic_rms=0.066978 fb_rms=0.282958 nbands=7
  band[0]: type=0 (peak)       min=60.00 Hz   max=95.89 Hz   (fc=77.95 Hz,   bw=35.89 Hz)  gain=-3.83 dB
  band[1]: type=0 (peak)       min=95.89 Hz   max=153.26 Hz  (fc=124.58 Hz,  bw=57.37 Hz)  gain=-1.16 dB
  band[2]: type=0 (peak)       min=153.26 Hz  max=244.95 Hz  (fc=199.11 Hz,  bw=91.69 Hz)  gain=+0.10 dB
  band[3]: type=0 (peak)       min=244.95 Hz  max=391.49 Hz  (fc=318.22 Hz,  bw=146.54 Hz) gain=+2.42 dB
  band[4]: type=0 (peak)       min=391.49 Hz  max=625.69 Hz  (fc=508.59 Hz,  bw=234.20 Hz) gain=+1.96 dB
  band[5]: type=0 (peak)       min=625.69 Hz  max=1000.00 Hz (fc=812.84 Hz,  bw=374.31 Hz) gain=+0.47 dB
  band[6]: type=2 (high-shelf) min=1250.00 Hz max=1750.00 Hz (fc=1500.00 Hz, bw=500.00 Hz) gain=-0.01 dB
```

---

## 2. Task 0.2 — `snd-aloop.ko` + `CamillaDSP` Verification on Live Station 2

### 2.1 Reproducible Cross-Compilation

- Build files: [Dockerfile.build](../deploy/camilladsp/Dockerfile.build) and [build.sh](../deploy/camilladsp/build.sh).
- Built `CamillaDSP v3.0.1` (`armv7-unknown-linux-gnueabihf`, `--no-default-features --features websocket`, `RUSTFLAGS="-C target-feature=+neon"`) in `ubuntu:18.04` (`libasound2-dev:armhf`, max `GLIBC_2.27 <= 2.30`).
- Stripped binary size: `4.8 MB`, deployed to `/data/camilladsp/camilladsp`.

### 2.2 ALSA, `snd-aloop`, and Boot Integration

- Loaded `/lib/modules/4.9.68/kernel/sound/drivers/snd-aloop.ko index=1 pcm_substreams=1`:
  - `card 0`: `AMLAUGESOUND`
  - `card 1`: `Loopback`
- Backups created in `/data/camilladsp/backups/` (`boot.sh.*`, `supervise.sh.*`, `etc_asound.conf.*`).
- `/etc/asound.conf` and `/system` remain untouched.
- [asound.conf](../deploy/camilladsp/asound.conf) deployed to `/data/camilladsp/asound.conf` (standalone with `pcm.hw`, `ctl.hw`, `timer.hw` to avoid `/usr/share/alsa/alsa.conf` `@hooks` reloading `/etc/asound.conf`):
  - `default` playback -> `aloop_plug` -> `dmix_aloop` (`hw:1,0,0`, `48000 Hz`, `S16_LE`, 2 ch, `ipc_key 3048`).
  - `default` capture -> `hw_feedback_and_mics` (`hw:0,2`, 16 ch) preserved untouched.
- [config.yml](../deploy/camilladsp/config.yml) (`chunksize: 512`, `48000 Hz`, `S16LE`, `hw:Loopback,1,0` -> `hw:0,0`) deployed to `/data/camilladsp/config.yml`.
- [watchdog.sh](../deploy/camilladsp/watchdog.sh) deployed to `/data/camilladsp/watchdog.sh` and hooked into `/data/pulsar/boot.sh` and `/data/pulsar/supervise.sh` (which exports `ALSA_CONFIG_PATH=/data/camilladsp/asound.conf` for `pulsar`).

### 2.3 Live Verification Results

- **WebSocket API (`ws://192.168.x.x:1234` from LAN host):**
  - `GetVersion`: `3.0.1`
  - `GetState`: `Running`
  - `SetConfig` hot-swap (adding 318.2 Hz `Peaking` +2.42 dB Biquad filter): `Ok`, `GetState` remained `Running`, playback peak rose from `-14.75 dBFS` to `-13.95 dBFS`, then restored to flat bypass `Ok`.
- **Stream stop/start test (2s 440 Hz tone -> 3s idle -> 2s 440 Hz tone):**
  - Play 1: `CapturePeak = [-14.75, -14.75]`, `PlaybackPeak = [-14.75, -14.75]`
  - Idle gap: `[-1000.0, -1000.0]`
  - Play 2: `CapturePeak = [-14.75, -14.75]`, `PlaybackPeak = [-13.95, -13.95]`
  - Exit code `0`, zero `snd-aloop` EPIPE/stall hangs, **0 xruns** during playback.
- **Resource usage (`chunksize: 512`):**
  - `CamillaDSP` `VmRSS`: `5212 kB` (~5.1 MB), `VmSize`: `29848 kB`, `GetProcessingLoad`: `0.107`–`0.292` (<0.3% DSP load; `0%` in `top`).
- **Audio & VQE health:**
  - `Pulsar` `hw:0,2` capture `state: RUNNING`, zero ALSA errors in `/tmp/pulsar.log`, `engram-core` and `Music Assistant` (`sendspin`) connected.
  - `hardvold` / `Master` (`102 [40%]`), `SY6045S Master Playback Volume` (`193`), `SY6045S EQ Switch` (`on`), and `SY6045S DRC Switch` (`on`) remain intact.
