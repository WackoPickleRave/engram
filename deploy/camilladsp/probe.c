#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef void* (*fn_Error_GetMessage)(void* err, ...);
typedef const char* (*fn_Error_GetMsg_t)(void* err);

typedef void* (*fn_SmartEq_Create)(const char* preset, void** out_handle);
typedef void (*fn_SmartEq_Free)(void* handle);
typedef void* (*fn_SmartEq_OnChunkStart)(void* handle);
typedef void* (*fn_SmartEq_OnMicReceived)(int ch, const float* samples, size_t n, void* handle);
typedef void* (*fn_SmartEq_OnSpeakerReceived)(int ch, const float* samples, size_t n, void* handle);
typedef void* (*fn_SmartEq_OnChunkFinish)(void* handle);
typedef void* (*fn_SmartEq_GetEqualizerConfig)(void* out_cfg, void* handle);
typedef void* (*fn_SmartEq_GetMicAndFeedbackRms)(float* mic_rms, float* fb_rms, void* handle);
typedef void* (*fn_SmartEq_ToString)(const char** out_str, size_t* out_len, void* handle);

typedef void* (*fn_EqCfg_Create)(void** out_cfg);
typedef void (*fn_EqCfg_Free)(void* cfg);
typedef int32_t (*fn_EqCfg_GetNBands)(const void* cfg);
typedef void* (*fn_EqCfg_GetBandConfig)(int idx, float* min_freq, float* max_freq, float* gain_db, int* type, const void* cfg);

static void check_err(void* err, const char* where, fn_Error_GetMsg_t get_msg) {
    if (err) {
        const char* msg = get_msg ? get_msg(err) : "(unknown)";
        fprintf(stderr, "[ERR] %s: %s\n", where, msg ? msg : "(null)");
    }
}

int main(int argc, char** argv) {
    if (argc < 2) {
        fprintf(stderr, "Usage: %s <raw_16ch_s16le_48k.pcm>\n", argv[0]);
        return 1;
    }

    const char* lib_path = "/system/vendor/quasar/libs/libyandex_evil.so";
    void* lib = dlopen(lib_path, RTLD_NOW);
    if (!lib) {
        fprintf(stderr, "dlopen(%s) failed: %s\n", lib_path, dlerror());
        return 1;
    }

    fn_Error_GetMsg_t err_msg = (fn_Error_GetMsg_t)dlsym(lib, "YandexVqeC_Error_GetMessage");
    fn_SmartEq_Create se_create = (fn_SmartEq_Create)dlsym(lib, "YandexVqeC_SmartEqualizer_Create");
    fn_SmartEq_Free se_free = (fn_SmartEq_Free)dlsym(lib, "YandexVqeC_SmartEqualizer_Free");
    fn_SmartEq_OnChunkStart se_start = (fn_SmartEq_OnChunkStart)dlsym(lib, "YandexVqeC_SmartEqualizer_OnChunkStart");
    fn_SmartEq_OnMicReceived se_mic = (fn_SmartEq_OnMicReceived)dlsym(lib, "YandexVqeC_SmartEqualizer_OnMicReceived");
    fn_SmartEq_OnSpeakerReceived se_spk = (fn_SmartEq_OnSpeakerReceived)dlsym(lib, "YandexVqeC_SmartEqualizer_OnSpeakerReceived");
    fn_SmartEq_OnChunkFinish se_finish = (fn_SmartEq_OnChunkFinish)dlsym(lib, "YandexVqeC_SmartEqualizer_OnChunkFinish");
    fn_SmartEq_GetEqualizerConfig se_get_cfg = (fn_SmartEq_GetEqualizerConfig)dlsym(lib, "YandexVqeC_SmartEqualizer_GetEqualizerConfig");
    fn_SmartEq_GetMicAndFeedbackRms se_get_rms = (fn_SmartEq_GetMicAndFeedbackRms)dlsym(lib, "YandexVqeC_SmartEqualizer_GetMicAndFeedbackRms");
    fn_SmartEq_ToString se_tostr = (fn_SmartEq_ToString)dlsym(lib, "YandexVqeC_SmartEqualizer_ToString");

    fn_EqCfg_Create cfg_create = (fn_EqCfg_Create)dlsym(lib, "YandexVqeC_EqualizerConfig_Create");
    fn_EqCfg_Free cfg_free = (fn_EqCfg_Free)dlsym(lib, "YandexVqeC_EqualizerConfig_Free");
    fn_EqCfg_GetNBands cfg_nbands = (fn_EqCfg_GetNBands)dlsym(lib, "YandexVqeC_EqualizerConfig_GetNBands");
    fn_EqCfg_GetBandConfig cfg_band = (fn_EqCfg_GetBandConfig)dlsym(lib, "YandexVqeC_EqualizerConfig_GetBandConfig");

    if (!se_create || !se_start || !se_mic || !se_spk || !se_finish || !se_get_cfg || !se_get_rms || !se_tostr || !cfg_create || !cfg_nbands || !cfg_band) {
        fprintf(stderr, "Missing required symbol(s)\n");
        return 1;
    }

    void* se = NULL;
    void* err = se_create("yandexmidi", &se);
    if (err || !se) {
        check_err(err, "SmartEqualizer_Create", err_msg);
        return 1;
    }

    void* cfg = NULL;
    err = cfg_create(&cfg);
    if (err || !cfg) {
        check_err(err, "EqualizerConfig_Create", err_msg);
        return 1;
    }

    FILE* f = fopen(argv[1], "rb");
    if (!f) {
        perror("fopen");
        return 1;
    }

    const size_t CHUNK = 1536;
    const size_t N_CH = 16;
    int16_t* raw = (int16_t*)malloc(CHUNK * N_CH * sizeof(int16_t));
    float* mic[4];
    float* spk[2];
    for (int i = 0; i < 4; i++) mic[i] = (float*)malloc(CHUNK * sizeof(float));
    for (int i = 0; i < 2; i++) spk[i] = (float*)malloc(CHUNK * sizeof(float));

    const int mic_map[4] = {0, 2, 4, 7};
    const int spk_map[2] = {8, 9};
    const float scale = 1.0f / 32768.0f;

    int spk_ch_count = 2;
    size_t chunk_idx = 0;
    size_t n_read;
    int repeat = argc >= 3 ? atoi(argv[2]) : 1;
    for (int rep = 0; rep < repeat; rep++) {
        rewind(f);
        while ((n_read = fread(raw, N_CH * sizeof(int16_t), CHUNK, f)) > 0) {
        for (size_t i = 0; i < n_read; i++) {
            for (int m = 0; m < 4; m++) mic[m][i] = (float)raw[i * N_CH + mic_map[m]] * scale;
            for (int s = 0; s < 2; s++) spk[s][i] = (float)raw[i * N_CH + spk_map[s]] * scale;
        }

        err = se_start(se);
        if (err) { check_err(err, "OnChunkStart", err_msg); break; }

        for (int m = 0; m < 4; m++) {
            err = se_mic(m, mic[m], n_read, se);
            if (err) { check_err(err, "OnMicReceived", err_msg); break; }
        }
        for (int s = 0; s < spk_ch_count; s++) {
            err = se_spk(s, spk[s], n_read, se);
            if (err) {
                if (chunk_idx == 0 && s == 1) {
                    fprintf(stderr, "Note: spk ch 1 rejected, falling back to 1 spk ch\n");
                    check_err(err, "OnSpeakerReceived(1)", err_msg);
                    spk_ch_count = 1;
                    err = NULL;
                } else {
                    check_err(err, "OnSpeakerReceived", err_msg);
                    break;
                }
            }
        }
        err = se_finish(se);
        if (err) { check_err(err, "OnChunkFinish", err_msg); break; }

        chunk_idx++;
        se_get_cfg(cfg, se);
        int32_t nb_now = cfg_nbands(cfg);
        if (nb_now > 0) {
            float m_rms = 0.0f, f_rms = 0.0f;
            se_get_rms(&m_rms, &f_rms, se);
            printf("[UPDATE at chunk %zu, %.2fs] mic_rms=%.6f fb_rms=%.6f nbands=%d\n",
                   chunk_idx, (double)(chunk_idx * CHUNK) / 48000.0, m_rms, f_rms, nb_now);
            for (int i = 0; i < nb_now; i++) {
                float min_freq = 0, max_freq = 0, gain_db = 0;
                int type = -1;
                cfg_band(i, &min_freq, &max_freq, &gain_db, &type, cfg);
                float fc = 0.5f * (min_freq + max_freq);
                float bw = max_freq - min_freq;
                printf("  band[%d]: type=%d min=%.2f max=%.2f (fc=%.2f Hz, bw=%.2f Hz) gain=%.4f dB\n",
                       i, type, min_freq, max_freq, fc, bw, gain_db);
            }
        } else if (chunk_idx % 124 == 0) {
            float m_rms = 0.0f, f_rms = 0.0f;
            se_get_rms(&m_rms, &f_rms, se);
            printf("[chunk %zu, %.2fs] mic_rms=%.6f fb_rms=%.6f nbands=%d\n",
                   chunk_idx, (double)(chunk_idx * CHUNK) / 48000.0, m_rms, f_rms, nb_now);
        }
    }
    }
    float m_rms = 0.0f, f_rms = 0.0f;
    err = se_get_rms(&m_rms, &f_rms, se);
    check_err(err, "GetMicAndFeedbackRms", err_msg);

    const char* s_ptr = NULL;
    size_t s_len = 0;
    err = se_tostr(&s_ptr, &s_len, se);
    check_err(err, "ToString", err_msg);

    err = se_get_cfg(cfg, se);
    check_err(err, "GetEqualizerConfig", err_msg);

    int32_t nb = cfg_nbands(cfg);
    printf("\n=== FINAL SUMMARY (%zu chunks, %.2fs) ===\n", chunk_idx, (double)(chunk_idx * CHUNK) / 48000.0);
    printf("GetMicAndFeedbackRms: mic_rms=%.6f fb_rms=%.6f\n", m_rms, f_rms);
    printf("ToString (%zu bytes): %.*s\n", s_len, (int)s_len, s_ptr ? s_ptr : "");
    printf("GetNBands: %d\n", nb);
    for (int i = 0; i < nb; i++) {
        float min_freq = 0, max_freq = 0, gain_db = 0;
        int type = -1;
        err = cfg_band(i, &min_freq, &max_freq, &gain_db, &type, cfg);
        check_err(err, "GetBandConfig", err_msg);
        float fc = 0.5f * (min_freq + max_freq);
        float bw = max_freq - min_freq;
        printf("  band[%d]: type=%d min=%.2f max=%.2f (fc=%.2f Hz, bw=%.2f Hz) gain=%.4f dB\n",
               i, type, min_freq, max_freq, fc, bw, gain_db);
    }

    fclose(f);
    free(raw);
    for (int i = 0; i < 4; i++) free(mic[i]);
    for (int i = 0; i < 2; i++) free(spk[i]);
    cfg_free(cfg);
    se_free(se);
    dlclose(lib);
    return 0;
}
