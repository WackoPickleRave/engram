import React, { useCallback, useEffect, useId, useRef, useState } from "react";
import {
  AudioLines,
  BookOpen,
  ChevronLeft,
  ChevronRight,
  FileText,
  MonitorPlay,
  ServerCog,
  Terminal,
} from "lucide-react";
import {
  Badge,
  Button,
  Card,
  Input,
  Metric,
  Screen,
  Segmented,
  Select,
  Slider,
  Switch,
  Tabs,
} from "@/andeus";
import { BrowserView } from "@/components/BrowserView";
import { CredentialsView } from "@/components/CredentialsView";
import { DocsView } from "@/components/DocsView";
import { LogsView } from "@/components/LogsView";
import { MessengersView } from "@/components/MessengersView";
import { SkillsView } from "@/components/SkillsView";
import { useIsMobile } from "@/hooks/useIsMobile";
import { apiFetch } from "@/lib/api";
import { fmtDuration, formatClock } from "@/lib/format";
import { DEFAULT_TTS_CHUNKER_SETTINGS, setCachedTtsChunkerSettings } from "@/lib/ttsChunker";
import type {
  DialogueSettings,
  OpenCodeSettings,
  RoomCorrectionState,
  StatusSnapshot,
  VoiceLocalSettings,
  VoicePipelineMode,
} from "@/types/engram";

const DEFAULT_DIALOGUE: DialogueSettings = {
  mode: "continuous",
  follow_up_min_sec: 3.0,
  follow_up_base_sec: 4.0,
  follow_up_ask_bonus_sec: 3.0,
  follow_up_max_sec: 8.0,
  follow_up_vad_threshold: 0.55,
  follow_up_vad_min_speech_ms: 220,
  closing_ack_mode: "brief",
  approval_timeout_sec: 15.0,
  notify_idle_silence_sec: 1.5,
  notify_coalesce_window_sec: 12.0,
};

const DEFAULT_OPENCODE_SETTINGS: OpenCodeSettings = {
  tool_progress_feedback_sec: 3.0,
};

const DEFAULT_MEDIA_DUCK_VOLUME = 20;
const DEFAULT_MEDIA_RADIO_FIXED_GAIN_DB = -7.0;

const DEFAULT_VOICE_LOCAL: VoiceLocalSettings = {
  vad: {
    threshold: 0.45,
    min_speech_ms: 150,
    silence_end_ms: 900,
    no_speech_timeout_sec: 6.0,
    max_utterance_sec: 45.0,
  },
  stt: {
    engine: "gigaam_onnx",
    model: "v4_e2e_ctc",
    quantization: "int8",
  },
  tts: {
    engine: "supertonic",
    voice: "F4",
    speaker: "baya",
    speed: 1.05,
    steps: 7,
    normalization: "tts",
    chunker: { ...DEFAULT_TTS_CHUNKER_SETTINGS },
    silence_trim: {
      threshold: 0.008,
      lead_pad_ms: 30,
      trail_pad_ms: 50,
      fade_ms: 5,
    },
  },
};

const SUPERTONIC_VOICE_OPTIONS = [
  "F1",
  "F2",
  "F3",
  "F4",
  "F5",
  "M1",
  "M2",
  "M3",
  "M4",
  "M5",
] as const;

const SILERO_SPEAKER_OPTIONS = ["baya", "kseniya", "xenia", "aidar", "eugene"] as const;

type NumericKind = "int" | "float";

type LocalVoiceNumericField =
  | "vad.min_speech_ms"
  | "vad.silence_end_ms"
  | "vad.no_speech_timeout_sec"
  | "vad.max_utterance_sec"
  | "tts.chunker.min_first_chars"
  | "tts.chunker.min_first_words"
  | "tts.chunker.min_next_chars"
  | "tts.chunker.clause_split_chars"
  | "tts.chunker.short_message_max_chars"
  | "tts.silence_trim.lead_pad_ms"
  | "tts.silence_trim.trail_pad_ms"
  | "tts.silence_trim.fade_ms"
  | "tts.silence_trim.threshold";

const LOCAL_VOICE_NUMERIC_KINDS: Record<LocalVoiceNumericField, NumericKind> = {
  "vad.min_speech_ms": "int",
  "vad.silence_end_ms": "int",
  "vad.no_speech_timeout_sec": "float",
  "vad.max_utterance_sec": "float",
  "tts.chunker.min_first_chars": "int",
  "tts.chunker.min_first_words": "int",
  "tts.chunker.min_next_chars": "int",
  "tts.chunker.clause_split_chars": "int",
  "tts.chunker.short_message_max_chars": "int",
  "tts.silence_trim.lead_pad_ms": "int",
  "tts.silence_trim.trail_pad_ms": "int",
  "tts.silence_trim.fade_ms": "int",
  "tts.silence_trim.threshold": "float",
};

function parseNumericDraft(
  raw: string,
  kind: NumericKind,
  bounds?: { min: number; max: number }
): { ok: true; value: number } | { ok: false; error: string } {
  const trimmed = raw.trim();
  if (!trimmed) {
    return { ok: false, error: "Обязательное поле" };
  }
  const value = Number(trimmed);
  if (!Number.isFinite(value)) {
    return { ok: false, error: "Введите число" };
  }
  if (kind === "int" && !Number.isInteger(value)) {
    return { ok: false, error: "Введите целое число" };
  }
  if (bounds && (value < bounds.min || value > bounds.max)) {
    return { ok: false, error: `Допустимо от ${bounds.min} до ${bounds.max}` };
  }
  return { ok: true, value };
}

function mergeVoiceLocalSettings(s: VoiceLocalSettings): VoiceLocalSettings {
  const mergedChunker = {
    ...DEFAULT_VOICE_LOCAL.tts.chunker,
    ...s.tts?.chunker,
  };
  const mergedSilenceTrim = {
    ...DEFAULT_VOICE_LOCAL.tts.silence_trim,
    ...s.tts?.silence_trim,
  };
  return {
    vad: { ...DEFAULT_VOICE_LOCAL.vad, ...s.vad },
    stt: { ...DEFAULT_VOICE_LOCAL.stt, ...s.stt },
    tts: {
      ...DEFAULT_VOICE_LOCAL.tts,
      ...s.tts,
      chunker: mergedChunker,
      silence_trim: mergedSilenceTrim,
    },
  };
}

function localVoiceNumericDraftsFrom(
  s: VoiceLocalSettings
): Record<LocalVoiceNumericField, string> {
  return {
    "vad.min_speech_ms": String(s.vad.min_speech_ms),
    "vad.silence_end_ms": String(s.vad.silence_end_ms),
    "vad.no_speech_timeout_sec": String(s.vad.no_speech_timeout_sec),
    "vad.max_utterance_sec": String(s.vad.max_utterance_sec),
    "tts.chunker.min_first_chars": String(s.tts.chunker.min_first_chars),
    "tts.chunker.min_first_words": String(s.tts.chunker.min_first_words),
    "tts.chunker.min_next_chars": String(s.tts.chunker.min_next_chars),
    "tts.chunker.clause_split_chars": String(s.tts.chunker.clause_split_chars),
    "tts.chunker.short_message_max_chars": String(s.tts.chunker.short_message_max_chars),
    "tts.silence_trim.lead_pad_ms": String(s.tts.silence_trim.lead_pad_ms),
    "tts.silence_trim.trail_pad_ms": String(s.tts.silence_trim.trail_pad_ms),
    "tts.silence_trim.fade_ms": String(s.tts.silence_trim.fade_ms),
    "tts.silence_trim.threshold": String(s.tts.silence_trim.threshold),
  };
}

function NumericField({
  id,
  label,
  value,
  error,
  min,
  max,
  step,
  disabled,
  className,
  onChange,
}: {
  id: string;
  label: string;
  value: string;
  error?: string;
  min: number;
  max: number;
  step: number;
  disabled?: boolean;
  className: string;
  onChange: (raw: string) => void;
}) {
  const errId = `${id}-err`;
  return (
    <label
      className={`flex flex-col gap-1 text-xs ${className} ${
        error ? "text-[var(--negative)]" : "text-[var(--text-2)]"
      }`}
    >
      <span>{label}</span>
      <input
        id={id}
        type="number"
        min={min}
        max={max}
        step={step}
        disabled={disabled}
        value={value}
        aria-invalid={error ? true : undefined}
        aria-describedby={error ? errId : undefined}
        onChange={(e) => onChange(e.target.value)}
        className="andeus-field tabular w-full"
      />
      {error && (
        <span id={errId} role="alert" className="andeus-field-error">
          {error}
        </span>
      )}
    </label>
  );
}

export type SystemSubTab =
  | "browser_cast"
  | "voice_audio"
  | "skills"
  | "services_account"
  | "logs"
  | "docs";

export type SystemMobileView = "menu" | "detail";

const SYSTEM_TABS: Array<{ value: SystemSubTab; label: string }> = [
  { value: "browser_cast", label: "Браузер & Cast" },
  { value: "voice_audio", label: "Голос и Аудио" },
  { value: "skills", label: "Скиллы" },
  { value: "services_account", label: "Сервисы и Аккаунт" },
  { value: "logs", label: "Логи" },
  { value: "docs", label: "Документация" },
];

export function SystemView({
  initialSubTab = "browser_cast",
  onSubTabChange,
  mobileView,
  onMobileViewChange,
  hasTopAlert = false,
  authRequiredBanner = false,
  statusSnap,
  demoMode,
  isDemoActive,
  token,
  authFeedback,
  onSaveToken,
  onToggleDemo,
  onUnauthorized,
  onRefreshStatus,
  skillsReloadRecommended = false,
  onSkillsReloadRecommendedChange,
  skillsDirty = false,
  onSkillsDirtyChange,
}: {
  initialSubTab?: SystemSubTab;
  onSubTabChange?: (next: SystemSubTab) => void;
  mobileView?: SystemMobileView;
  onMobileViewChange?: (next: SystemMobileView) => void;
  hasTopAlert?: boolean;
  authRequiredBanner?: boolean;
  statusSnap: StatusSnapshot | null;
  demoMode: boolean;
  isDemoActive: boolean;
  token: string;
  authFeedback: string;
  onSaveToken: (next: string) => void;
  onToggleDemo: () => void;
  onUnauthorized: () => void;
  onRefreshStatus: () => void;
  skillsReloadRecommended?: boolean;
  onSkillsReloadRecommendedChange?: (next: boolean) => void;
  skillsDirty?: boolean;
  onSkillsDirtyChange?: (dirty: boolean) => void;
}) {
  const isMobile = useIsMobile();
  const [subTab, setSubTab] = useState<SystemSubTab>(initialSubTab);
  const [innerMobileView, setInnerMobileView] = useState<SystemMobileView>("menu");
  const currentMobileView = mobileView ?? innerMobileView;
  const showMobileMenu = isMobile && currentMobileView === "menu";
  const showMobileDetail = isMobile && currentMobileView === "detail";

  useEffect(() => {
    setSubTab(initialSubTab);
  }, [initialSubTab]);

  const setMobileView = (next: SystemMobileView) => {
    if (mobileView === undefined) setInnerMobileView(next);
    onMobileViewChange?.(next);
  };

  const confirmLeaveSkills = () => {
    if (subTab !== "skills" || !skillsDirty) return true;
    const ok = window.confirm(
      "В редакторе скиллов есть несохранённые изменения. Покинуть раздел?"
    );
    if (ok) onSkillsDirtyChange?.(false);
    return ok;
  };

  const handleSubTabChange = (next: SystemSubTab) => {
    if (next !== subTab && !confirmLeaveSkills()) return;
    setSubTab(next);
    onSubTabChange?.(next);
  };

  const handleOpenMobileSection = (next: SystemSubTab) => {
    handleSubTabChange(next);
    setMobileView("detail");
    window.scrollTo?.(0, 0);
  };

  const handleBackToMobileMenu = () => {
    if (!confirmLeaveSkills()) return;
    setMobileView("menu");
    window.scrollTo?.(0, 0);
  };

  const [tokenInput, setTokenInput] = useState(token);
  const [opencodeKeyInput, setOpencodeKeyInput] = useState("");
  const [alibabaKeyInput, setAlibabaKeyInput] = useState("");
  const [workspaceIdInput, setWorkspaceIdInput] = useState("");
  const workspaceDirtyRef = useRef(false);
  const [credsBusy, setCredsBusy] = useState(false);
  const [credsFeedback, setCredsFeedback] = useState("");
  const [credsFeedbackError, setCredsFeedbackError] = useState(false);
  const [opencodeReloading, setOpencodeReloading] = useState(false);
  const [opencodeFeedback, setOpencodeFeedback] = useState("");
  const [opencodeErr, setOpencodeErr] = useState("");
  const [voiceFeedback, setVoiceFeedback] = useState("");
  const [outputGain, setOutputGain] = useState(3.0);
  const [outputGainFeedback, setOutputGainFeedback] = useState("");
  const [outputGainFeedbackError, setOutputGainFeedbackError] = useState(false);
  const outputGainDraggingRef = useRef(false);
  const lastSavedOutputGainRef = useRef(3.0);
  const outputGainInFlightRef = useRef(false);
  const pendingOutputGainRef = useRef<number | null>(null);

  const [barkConfigured, setBarkConfigured] = useState(false);
  const [barkServerUrl, setBarkServerUrl] = useState("");
  const [barkKeyInput, setBarkKeyInput] = useState("");
  const [barkBusy, setBarkBusy] = useState(false);
  const [barkFeedback, setBarkFeedback] = useState("");
  const [barkFeedbackError, setBarkFeedbackError] = useState(false);

  const fieldIdPrefix = useId();
  const [dialogue, setDialogue] = useState<DialogueSettings>(DEFAULT_DIALOGUE);
  const [dialogueBaseSecDraft, setDialogueBaseSecDraft] = useState(
    String(DEFAULT_DIALOGUE.follow_up_base_sec)
  );
  const [dialogueApprovalSecDraft, setDialogueApprovalSecDraft] = useState(
    String(DEFAULT_DIALOGUE.approval_timeout_sec)
  );
  const [dialogueNotifyIdleDraft, setDialogueNotifyIdleDraft] = useState(
    String(DEFAULT_DIALOGUE.notify_idle_silence_sec)
  );
  const [dialogueNotifyCoalesceDraft, setDialogueNotifyCoalesceDraft] = useState(
    String(DEFAULT_DIALOGUE.notify_coalesce_window_sec)
  );
  const [dialogueTimingBusy, setDialogueTimingBusy] = useState(false);
  const [dialogueTimingFeedback, setDialogueTimingFeedback] = useState("");
  const [dialogueTimingFeedbackError, setDialogueTimingFeedbackError] = useState(false);
  const [dialogueFeedback, setDialogueFeedback] = useState("");

  const [localVoice, setLocalVoice] = useState<VoiceLocalSettings>(DEFAULT_VOICE_LOCAL);
  const [localVoiceDrafts, setLocalVoiceDrafts] = useState<
    Record<LocalVoiceNumericField, string>
  >(() => localVoiceNumericDraftsFrom(DEFAULT_VOICE_LOCAL));
  const [localVoiceBusy, setLocalVoiceBusy] = useState(false);
  const [localVoiceFeedback, setLocalVoiceFeedback] = useState("");
  const [localVoiceFeedbackError, setLocalVoiceFeedbackError] = useState(false);

  const [musicMode, setMusicMode] = useState<"link" | "browser">("link");
  const [musicService, setMusicService] = useState("youtube_music");
  const [musicFeedback, setMusicFeedback] = useState("");
  const [mediaDuckVolumeDraft, setMediaDuckVolumeDraft] = useState(
    String(DEFAULT_MEDIA_DUCK_VOLUME)
  );
  const [mediaRadioGainDraft, setMediaRadioGainDraft] = useState(
    String(DEFAULT_MEDIA_RADIO_FIXED_GAIN_DB)
  );
  const [mediaAudioBusy, setMediaAudioBusy] = useState(false);
  const [mediaAudioFeedback, setMediaAudioFeedback] = useState("");
  const [mediaAudioFeedbackError, setMediaAudioFeedbackError] = useState(false);

  const [opencodeToolProgressDraft, setOpencodeToolProgressDraft] = useState(
    String(DEFAULT_OPENCODE_SETTINGS.tool_progress_feedback_sec)
  );
  const [opencodeSettingsBusy, setOpencodeSettingsBusy] = useState(false);
  const [opencodeSettingsFeedback, setOpencodeSettingsFeedback] = useState("");
  const [opencodeSettingsFeedbackError, setOpencodeSettingsFeedbackError] = useState(false);

  const [maUser, setMaUser] = useState("");
  const [maPass, setMaPass] = useState("");
  const [maBusy, setMaBusy] = useState(false);
  const [maFeedback, setMaFeedback] = useState("");

  const [rc, setRc] = useState<RoomCorrectionState | null>(null);
  const [rcBusy, setRcBusy] = useState(false);
  const [levelingDraft, setLevelingDraft] = useState(0);
  const [levelingFeedback, setLevelingFeedback] = useState("");
  const levelingDraggingRef = useRef(false);
  const rcSeqRef = useRef(0);

  useEffect(() => {
    setTokenInput(token);
  }, [token]);

  useEffect(() => {
    if (!workspaceDirtyRef.current && statusSnap?.opencode?.workspace_id !== undefined) {
      setWorkspaceIdInput(statusSnap.opencode.workspace_id || "");
    }
  }, [statusSnap?.opencode?.workspace_id]);

  const loadBarkStatus = useCallback(async () => {
    if (isDemoActive) return;
    const res = await apiFetch<{
      ok?: boolean;
      configured?: boolean;
      server_url?: string;
    }>("/api/notify/status", { demoMode, onUnauthorized });
    if (res.ok && res.data) {
      setBarkConfigured(Boolean(res.data.configured));
      setBarkServerUrl(res.data.server_url || "");
    }
  }, [demoMode, isDemoActive, onUnauthorized]);

  const loadOpencodeSettings = useCallback(async () => {
    if (isDemoActive) return;
    const res = await apiFetch<{ ok?: boolean; settings?: OpenCodeSettings }>(
      "/api/opencode/settings",
      { demoMode, onUnauthorized }
    );
    if (
      res.ok &&
      typeof res.data?.settings?.tool_progress_feedback_sec === "number" &&
      Number.isFinite(res.data.settings.tool_progress_feedback_sec)
    ) {
      setOpencodeToolProgressDraft(String(res.data.settings.tool_progress_feedback_sec));
    }
  }, [demoMode, isDemoActive, onUnauthorized]);

  useEffect(() => {
    if (subTab === "services_account" && !showMobileMenu) {
      void loadBarkStatus();
      void loadOpencodeSettings();
    }
  }, [subTab, showMobileMenu, loadBarkStatus, loadOpencodeSettings]);

  const saveBarkKey = async (nextKey: string) => {
    if (barkBusy || isDemoActive) return;
    setBarkBusy(true);
    setBarkFeedback("");
    setBarkFeedbackError(false);
    const res = await apiFetch<{ ok?: boolean; configured?: boolean; error?: string }>(
      "/api/notify/settings",
      {
        method: "POST",
        body: { device_key: nextKey.trim() },
        demoMode,
        onUnauthorized,
      }
    );
    setBarkBusy(false);
    if (res.ok && res.data?.ok) {
      const configured = Boolean(res.data.configured);
      setBarkConfigured(configured);
      setBarkKeyInput("");
      setBarkFeedback(configured ? "Токен Bark сохранён" : "Токен Bark очищен");
      onRefreshStatus();
    } else if (!res.unauthorized) {
      setBarkFeedbackError(true);
      setBarkFeedback(res.data?.error || res.error || "Не удалось сохранить токен Bark");
    }
  };

  const sendBarkTest = async () => {
    if (barkBusy || isDemoActive) return;
    setBarkBusy(true);
    setBarkFeedback("");
    setBarkFeedbackError(false);
    const res = await apiFetch<{ ok?: boolean; error?: string }>("/api/notify/send", {
      method: "POST",
      body: {
        title: "ENGRAM",
        body: "Тестовое уведомление Bark работает!",
      },
      demoMode,
      onUnauthorized,
    });
    setBarkBusy(false);
    if (res.ok && res.data?.ok) {
      setBarkFeedback("Тестовое уведомление отправлено на телефон");
    } else if (!res.unauthorized) {
      setBarkFeedbackError(true);
      setBarkFeedback(res.data?.error || res.error || "Не удалось отправить уведомление");
    }
  };

  const loadDialogue = useCallback(async () => {
    const res = await apiFetch<{ settings?: DialogueSettings }>("/api/dialogue/settings", {
      onUnauthorized,
    });
    if (res.ok && res.data?.settings) {
      const merged = { ...DEFAULT_DIALOGUE, ...res.data.settings };
      setDialogue(merged);
      setDialogueBaseSecDraft(String(merged.follow_up_base_sec));
      setDialogueApprovalSecDraft(String(merged.approval_timeout_sec));
      setDialogueNotifyIdleDraft(String(merged.notify_idle_silence_sec));
      setDialogueNotifyCoalesceDraft(String(merged.notify_coalesce_window_sec));
    }
  }, [onUnauthorized]);

  const loadOutputGain = useCallback(async () => {
    if (isDemoActive) return;
    const res = await apiFetch<{ ok?: boolean; output_gain?: number }>(
      "/api/voice/output-gain",
      { demoMode, onUnauthorized }
    );
    if (res.ok && typeof res.data?.output_gain === "number" && Number.isFinite(res.data.output_gain)) {
      const rounded = Math.round(res.data.output_gain * 10) / 10;
      lastSavedOutputGainRef.current = rounded;
      if (!outputGainDraggingRef.current) {
        setOutputGain(rounded);
      }
    }
  }, [demoMode, isDemoActive, onUnauthorized]);

  const loadLocalVoice = useCallback(async () => {
    if (isDemoActive) return;
    const res = await apiFetch<{ ok?: boolean; settings?: VoiceLocalSettings }>(
      "/api/voice/local-settings",
      { demoMode, onUnauthorized }
    );
    if (res.ok && res.data?.settings) {
      const merged = mergeVoiceLocalSettings(res.data.settings);
      setCachedTtsChunkerSettings(merged.tts.chunker);
      setLocalVoice(merged);
      setLocalVoiceDrafts(localVoiceNumericDraftsFrom(merged));
    }
  }, [demoMode, isDemoActive, onUnauthorized]);

  const loadMusicMode = useCallback(async () => {
    const res = await apiFetch<{
      mode?: "link" | "browser";
      browser_music_service?: string;
      duck_volume?: number;
      radio_fixed_gain_db?: number;
    }>("/api/media/playback-mode", { demoMode, onUnauthorized });
    if (res.ok && res.data) {
      if (res.data.mode) setMusicMode(res.data.mode);
      if (res.data.browser_music_service) setMusicService(res.data.browser_music_service);
      if (typeof res.data.duck_volume === "number" && Number.isFinite(res.data.duck_volume)) {
        setMediaDuckVolumeDraft(String(res.data.duck_volume));
      }
      if (
        typeof res.data.radio_fixed_gain_db === "number" &&
        Number.isFinite(res.data.radio_fixed_gain_db)
      ) {
        setMediaRadioGainDraft(String(res.data.radio_fixed_gain_db));
      }
    }
  }, [demoMode, onUnauthorized]);

  const loadRoomCorrection = useCallback(async () => {
    const seq = ++rcSeqRef.current;
    const res = await apiFetch<RoomCorrectionState>("/api/audio/room-correction", {
      onUnauthorized,
    });
    if (seq !== rcSeqRef.current) return;
    if (res.ok && res.data) {
      setRc(res.data);
      if (!levelingDraggingRef.current) {
        setLevelingDraft(Math.round(res.data.loudness_leveling ?? 0));
      }
    }
  }, [onUnauthorized]);

  useEffect(() => {
    void loadDialogue();
    void loadOutputGain();
    void loadLocalVoice();
    void loadMusicMode();
    void loadRoomCorrection();
  }, [loadDialogue, loadOutputGain, loadLocalVoice, loadMusicMode, loadRoomCorrection]);

  useEffect(() => {
    if (!rc?.calibrating) return;
    const id = window.setInterval(() => void loadRoomCorrection(), 2000);
    return () => window.clearInterval(id);
  }, [rc?.calibrating, loadRoomCorrection]);

  const saveDialogue = async (next: DialogueSettings) => {
    setDialogue(next);
    if (isDemoActive) return;
    setDialogueFeedback("Сохранение…");
    const res = await apiFetch<{ ok?: boolean; settings?: DialogueSettings; error?: string }>(
      "/api/dialogue/settings",
      { method: "POST", body: next, onUnauthorized }
    );
    if (res.ok && res.data?.ok !== false) {
      if (res.data?.settings) {
        const merged = { ...DEFAULT_DIALOGUE, ...res.data.settings };
        setDialogue(merged);
        setDialogueApprovalSecDraft(String(merged.approval_timeout_sec));
        setDialogueNotifyIdleDraft(String(merged.notify_idle_silence_sec));
        setDialogueNotifyCoalesceDraft(String(merged.notify_coalesce_window_sec));
      }
      setDialogueFeedback("Сохранено");
    } else {
      setDialogueFeedback(res.error || "Ошибка сохранения");
    }
  };

  const dialogueBaseSecParsed = parseNumericDraft(dialogueBaseSecDraft, "float");
  const dialogueBaseSecError = dialogueBaseSecParsed.ok
    ? undefined
    : dialogueBaseSecParsed.error;

  const dialogueApprovalParsed = parseNumericDraft(dialogueApprovalSecDraft, "float", {
    min: 5,
    max: 60,
  });
  const dialogueNotifyIdleParsed = parseNumericDraft(dialogueNotifyIdleDraft, "float", {
    min: 0.5,
    max: 10,
  });
  const dialogueNotifyCoalesceParsed = parseNumericDraft(dialogueNotifyCoalesceDraft, "float", {
    min: 0,
    max: 60,
  });
  const hasDialogueTimingErrors =
    !dialogueApprovalParsed.ok || !dialogueNotifyIdleParsed.ok || !dialogueNotifyCoalesceParsed.ok;

  const saveDialogueTimings = async (e: React.FormEvent) => {
    e.preventDefault();
    if (
      dialogueTimingBusy ||
      isDemoActive ||
      !dialogueApprovalParsed.ok ||
      !dialogueNotifyIdleParsed.ok ||
      !dialogueNotifyCoalesceParsed.ok
    ) {
      return;
    }
    setDialogueTimingBusy(true);
    setDialogueTimingFeedback("");
    setDialogueTimingFeedbackError(false);
    const patch = {
      approval_timeout_sec: dialogueApprovalParsed.value,
      notify_idle_silence_sec: dialogueNotifyIdleParsed.value,
      notify_coalesce_window_sec: dialogueNotifyCoalesceParsed.value,
    };
    const res = await apiFetch<{ ok?: boolean; settings?: DialogueSettings; error?: string }>(
      "/api/dialogue/settings",
      { method: "POST", body: patch, demoMode, onUnauthorized }
    );
    setDialogueTimingBusy(false);
    if (res.ok && res.data?.ok !== false) {
      const saved = { ...patch, ...res.data?.settings };
      setDialogue((prev) => ({ ...prev, ...saved }));
      setDialogueApprovalSecDraft(String(saved.approval_timeout_sec));
      setDialogueNotifyIdleDraft(String(saved.notify_idle_silence_sec));
      setDialogueNotifyCoalesceDraft(String(saved.notify_coalesce_window_sec));
      setDialogueTimingFeedback("Сохранено и применено сразу");
    } else if (!res.unauthorized) {
      setDialogueTimingFeedbackError(true);
      setDialogueTimingFeedback(res.data?.error || res.error || "Не удалось сохранить таймауты");
    }
  };

  const mediaDuckVolumeParsed = parseNumericDraft(mediaDuckVolumeDraft, "int", {
    min: 5,
    max: 80,
  });
  const mediaRadioGainParsed = parseNumericDraft(mediaRadioGainDraft, "float", {
    min: -20,
    max: 10,
  });
  const hasMediaAudioErrors = !mediaDuckVolumeParsed.ok || !mediaRadioGainParsed.ok;

  const saveMediaAudioSettings = async (e: React.FormEvent) => {
    e.preventDefault();
    if (mediaAudioBusy || isDemoActive || !mediaDuckVolumeParsed.ok || !mediaRadioGainParsed.ok) {
      return;
    }
    setMediaAudioBusy(true);
    setMediaAudioFeedback("");
    setMediaAudioFeedbackError(false);
    const res = await apiFetch<{
      ok?: boolean;
      duck_volume?: number;
      radio_fixed_gain_db?: number;
      error?: string;
    }>("/api/media/playback-mode", {
      method: "POST",
      body: {
        duck_volume: mediaDuckVolumeParsed.value,
        radio_fixed_gain_db: mediaRadioGainParsed.value,
      },
      demoMode,
      onUnauthorized,
    });
    setMediaAudioBusy(false);
    if (res.ok && res.data?.ok !== false) {
      if (typeof res.data?.duck_volume === "number" && Number.isFinite(res.data.duck_volume)) {
        setMediaDuckVolumeDraft(String(res.data.duck_volume));
      }
      if (
        typeof res.data?.radio_fixed_gain_db === "number" &&
        Number.isFinite(res.data.radio_fixed_gain_db)
      ) {
        setMediaRadioGainDraft(String(res.data.radio_fixed_gain_db));
      }
      setMediaAudioFeedback("Сохранено и применено сразу");
    } else if (!res.unauthorized) {
      setMediaAudioFeedbackError(true);
      setMediaAudioFeedback(res.data?.error || res.error || "Не удалось сохранить параметры аудио");
    }
  };

  const opencodeToolProgressParsed = parseNumericDraft(opencodeToolProgressDraft, "float", {
    min: 1,
    max: 15,
  });

  const saveOpencodeSettings = async (e: React.FormEvent) => {
    e.preventDefault();
    if (opencodeSettingsBusy || isDemoActive || !opencodeToolProgressParsed.ok) return;
    setOpencodeSettingsBusy(true);
    setOpencodeSettingsFeedback("");
    setOpencodeSettingsFeedbackError(false);
    const res = await apiFetch<{ ok?: boolean; settings?: OpenCodeSettings; error?: string }>(
      "/api/opencode/settings",
      {
        method: "POST",
        body: { tool_progress_feedback_sec: opencodeToolProgressParsed.value },
        demoMode,
        onUnauthorized,
      }
    );
    setOpencodeSettingsBusy(false);
    if (res.ok && res.data?.ok !== false) {
      if (
        typeof res.data?.settings?.tool_progress_feedback_sec === "number" &&
        Number.isFinite(res.data.settings.tool_progress_feedback_sec)
      ) {
        setOpencodeToolProgressDraft(String(res.data.settings.tool_progress_feedback_sec));
      }
      setOpencodeSettingsFeedback("Сохранено и применено сразу");
    } else if (!res.unauthorized) {
      setOpencodeSettingsFeedbackError(true);
      setOpencodeSettingsFeedback(
        res.data?.error || res.error || "Не удалось сохранить параметры OpenCode"
      );
    }
  };

  const localVoiceErrors: Partial<Record<LocalVoiceNumericField, string>> = {};
  for (const field of Object.keys(LOCAL_VOICE_NUMERIC_KINDS) as LocalVoiceNumericField[]) {
    const parsed = parseNumericDraft(localVoiceDrafts[field], LOCAL_VOICE_NUMERIC_KINDS[field]);
    if (!parsed.ok) {
      localVoiceErrors[field] = parsed.error;
    }
  }
  const hasLocalVoiceErrors = Object.keys(localVoiceErrors).length > 0;

  const updateLocalVoiceNumber = (
    field: LocalVoiceNumericField,
    raw: string,
    apply: (prev: VoiceLocalSettings, value: number) => VoiceLocalSettings
  ) => {
    setLocalVoiceDrafts((prev) => ({ ...prev, [field]: raw }));
    const parsed = parseNumericDraft(raw, LOCAL_VOICE_NUMERIC_KINDS[field]);
    if (parsed.ok) {
      setLocalVoice((prev) => apply(prev, parsed.value));
    }
  };

  const saveLocalVoice = async (e: React.FormEvent) => {
    e.preventDefault();
    if (localVoiceBusy || isDemoActive || hasLocalVoiceErrors) return;
    setLocalVoiceBusy(true);
    setLocalVoiceFeedback("");
    setLocalVoiceFeedbackError(false);
    const res = await apiFetch<{
      ok?: boolean;
      settings?: VoiceLocalSettings;
      restart_required?: boolean;
      applied_live?: boolean;
      reload_error?: string;
      error?: string;
    }>("/api/voice/local-settings", {
      method: "POST",
      body: localVoice,
      demoMode,
      onUnauthorized,
    });
    setLocalVoiceBusy(false);
    if (res.ok && res.data?.ok) {
      if (res.data.settings) {
        const merged = mergeVoiceLocalSettings(res.data.settings);
        setCachedTtsChunkerSettings(merged.tts.chunker);
        setLocalVoice(merged);
        setLocalVoiceDrafts(localVoiceNumericDraftsFrom(merged));
      } else {
        setCachedTtsChunkerSettings(localVoice.tts.chunker);
      }
      setLocalVoiceFeedback(
        res.data.restart_required
          ? `Сохранено в engram.yaml; параметры VAD применены сразу. Для новых параметров STT/TTS перезапустите engram-ml-worker.${
              res.data.reload_error ? ` (${res.data.reload_error})` : ""
            }`
          : "Сохранено в engram.yaml и применено сразу."
      );
      onRefreshStatus();
    } else if (!res.unauthorized) {
      setLocalVoiceFeedbackError(true);
      setLocalVoiceFeedback(
        res.data?.error || res.error || "Не удалось сохранить настройки локальной речи"
      );
    }
  };

  const saveOutputGain = async (next: number) => {
    const clamped = Math.max(0.5, Math.min(10.0, Math.round(next * 10) / 10));
    setOutputGain(clamped);
    outputGainDraggingRef.current = false;
    if (isDemoActive) return;
    if (outputGainInFlightRef.current) {
      pendingOutputGainRef.current = clamped;
      return;
    }
    outputGainInFlightRef.current = true;
    try {
      let target: number | null = clamped;
      while (target !== null) {
        const valueToSave = target;
        pendingOutputGainRef.current = null;
        setOutputGainFeedback("Сохранение…");
        setOutputGainFeedbackError(false);
        const res = await apiFetch<{ ok?: boolean; output_gain?: number; error?: string }>(
          "/api/voice/output-gain",
          {
            method: "POST",
            body: { output_gain: valueToSave },
            demoMode,
            onUnauthorized,
          }
        );
        const queued = pendingOutputGainRef.current;
        if (res.ok && res.data?.ok !== false) {
          const saved =
            typeof res.data?.output_gain === "number" && Number.isFinite(res.data.output_gain)
              ? Math.round(res.data.output_gain * 10) / 10
              : valueToSave;
          lastSavedOutputGainRef.current = saved;
          if (queued === null && !outputGainDraggingRef.current) {
            setOutputGain(saved);
          }
          setOutputGainFeedback("Сохранено в engram.yaml");
          onRefreshStatus();
        } else if (!res.unauthorized) {
          if (queued === null && !outputGainDraggingRef.current) {
            setOutputGain(lastSavedOutputGainRef.current);
          }
          setOutputGainFeedbackError(true);
          setOutputGainFeedback(
            res.data?.error || res.error || "Не удалось сохранить громкость голоса"
          );
        }
        target = pendingOutputGainRef.current;
      }
    } finally {
      outputGainInFlightRef.current = false;
    }
  };

  const setVoiceMode = async (mode: VoicePipelineMode) => {
    if (isDemoActive) return;
    setVoiceFeedback("Переключение…");
    const res = await apiFetch<{ ok?: boolean; error?: string }>("/api/voice/mode", {
      method: "POST",
      body: { mode },
      onUnauthorized,
    });
    if (res.ok && res.data?.ok !== false) {
      setVoiceFeedback("Режим обновлён");
      onRefreshStatus();
    } else {
      setVoiceFeedback(res.error || "Ошибка переключения");
    }
  };

  const updateMusicMode = async (patch: {
    mode?: "link" | "browser";
    browser_music_service?: string;
  }) => {
    if (patch.mode) setMusicMode(patch.mode);
    if (patch.browser_music_service) setMusicService(patch.browser_music_service);
    if (isDemoActive) return;
    setMusicFeedback("Сохранение…");
    const res = await apiFetch<{ ok?: boolean; error?: string }>("/api/media/playback-mode", {
      method: "POST",
      body: patch,
      onUnauthorized,
    });
    setMusicFeedback(res.ok && res.data?.ok !== false ? "Сохранено" : res.error || "Ошибка");
  };

  const connectMa = async (e: React.FormEvent) => {
    e.preventDefault();
    if (isDemoActive || !maUser.trim() || !maPass) return;
    setMaBusy(true);
    setMaFeedback("");
    const res = await apiFetch<{ ok?: boolean; error?: string }>(
      "/api/media/music-assistant/connect",
      {
        method: "POST",
        body: { username: maUser.trim(), password: maPass },
        demoMode,
        onUnauthorized,
        maAuthException: true,
      }
    );
    setMaBusy(false);
    if (res.ok && res.data?.ok !== false) {
      setMaPass("");
      setMaFeedback("Подключено");
      onRefreshStatus();
    } else {
      setMaFeedback(res.error || "Ошибка входа в Music Assistant");
    }
  };

  const navigateToServicesAccount = () => {
    handleSubTabChange("services_account");
    if (isMobile) {
      setMobileView("detail");
    }
    window.scrollTo?.(0, 0);
  };

  const saveCredentials = async (payload: {
    opencode_api_key?: string;
    alibaba_api_key?: string;
    workspace_id?: string;
  }) => {
    if (credsBusy || isDemoActive) return;
    if (
      payload.opencode_api_key === undefined &&
      payload.alibaba_api_key === undefined &&
      payload.workspace_id === undefined
    ) {
      return;
    }
    setCredsBusy(true);
    setCredsFeedback("");
    setCredsFeedbackError(false);
    const res = await apiFetch<{
      ok?: boolean;
      opencode_api_key_set?: boolean;
      alibaba_api_key_set?: boolean;
      workspace_id?: string;
      status?: string;
      error?: string;
    }>("/api/opencode/credentials", {
      method: "POST",
      body: payload,
      demoMode,
      onUnauthorized,
    });
    setCredsBusy(false);
    if (res.ok && res.data?.ok) {
      if (payload.opencode_api_key !== undefined) setOpencodeKeyInput("");
      if (payload.alibaba_api_key !== undefined) setAlibabaKeyInput("");
      if (payload.workspace_id !== undefined) {
        workspaceDirtyRef.current = false;
        setWorkspaceIdInput(res.data.workspace_id ?? payload.workspace_id);
      }
      setCredsFeedback("Ключи сохранены в engram.yaml");
      onRefreshStatus();
    } else if (!res.unauthorized) {
      setCredsFeedbackError(true);
      setCredsFeedback(res.data?.error || res.error || "Не удалось сохранить ключи");
    }
  };

  const handleCredentialsSubmit = (e: React.FormEvent) => {
    e.preventDefault();
    const payload: {
      opencode_api_key?: string;
      alibaba_api_key?: string;
      workspace_id?: string;
    } = {};
    if (opencodeKeyInput.trim()) {
      payload.opencode_api_key = opencodeKeyInput.trim();
    }
    if (alibabaKeyInput.trim()) {
      payload.alibaba_api_key = alibabaKeyInput.trim();
    }
    const currentWs = statusSnap?.opencode?.workspace_id || "";
    if (workspaceIdInput.trim() !== currentWs) {
      payload.workspace_id = workspaceIdInput.trim();
    }
    void saveCredentials(payload);
  };

  const reloadOpencode = async () => {
    if (isDemoActive || opencodeReloading) return;
    setOpencodeReloading(true);
    setOpencodeErr("");
    setOpencodeFeedback("");
    const res = await apiFetch<{ ok?: boolean; error?: string }>("/api/opencode/reload", {
      method: "POST",
      demoMode,
      onUnauthorized,
    });
    setOpencodeReloading(false);
    if (res.ok && res.data?.ok !== false) {
      setOpencodeFeedback("OpenCode перезагружен");
      onRefreshStatus();
    } else if (!res.unauthorized) {
      setOpencodeErr(res.data?.error || res.error || "Не удалось перезагрузить OpenCode");
    }
  };

  const toggleRc = async (enabled: boolean) => {
    if (isDemoActive || rcBusy) return;
    setRcBusy(true);
    const res = await apiFetch<RoomCorrectionState & { ok?: boolean; error?: string }>(
      "/api/audio/room-correction/toggle",
      { method: "POST", body: { enabled }, onUnauthorized }
    );
    setRcBusy(false);
    if (res.ok && res.data && res.data.ok !== false) setRc(res.data);
  };

  const startCalibration = async () => {
    if (isDemoActive || rcBusy) return;
    setRcBusy(true);
    const res = await apiFetch<RoomCorrectionState & { ok?: boolean; error?: string }>(
      "/api/audio/room-correction/calibrate",
      { method: "POST", onUnauthorized }
    );
    setRcBusy(false);
    if (res.ok && res.data && res.data.ok !== false) {
      setRc(res.data);
      setLevelingDraft(Math.round(res.data.loudness_leveling ?? 0));
    }
  };

  const saveLeveling = async (next: number) => {
    const clamped = Math.max(0, Math.min(100, Math.round(next)));
    setLevelingDraft(clamped);
    levelingDraggingRef.current = false;
    if (isDemoActive || rcBusy || !rc?.available || rc?.calibrating) return;
    setRcBusy(true);
    setLevelingFeedback("Применение…");
    const res = await apiFetch<RoomCorrectionState & { ok?: boolean; error?: string }>(
      "/api/audio/leveling",
      { method: "POST", body: { leveling: clamped }, onUnauthorized }
    );
    setRcBusy(false);
    if (res.ok && res.data && res.data.ok !== false) {
      setRc(res.data);
      setLevelingDraft(Math.round(res.data.loudness_leveling ?? clamped));
      setLevelingFeedback(clamped === 0 ? "Выключено" : `Установлено ${clamped}%`);
    } else {
      setLevelingDraft(Math.round(rc.loudness_leveling ?? 0));
      setLevelingFeedback(res.error || "Ошибка применения");
    }
  };

  const formatLevelingLabel = (val: number) => {
    const n = Math.round(val);
    if (n <= 0) return "Выкл (0%)";
    if (n <= 40) return `Мягко · ${n}%`;
    if (n <= 75) return `Баланс · ${n}%`;
    return `Ночь · ${n}%`;
  };

  const opencode = statusSnap?.opencode;
  const opencodeKeySet = Boolean(opencode?.opencode_api_key_set);
  const alibabaKeySet = Boolean(
    opencode?.alibaba_api_key_set ?? statusSnap?.voice?.realtime_configured
  );
  const opencodeReady =
    Boolean(opencode?.connected ?? opencode?.authenticated) &&
    opencode?.authenticated !== false;

  const voiceMode: VoicePipelineMode =
    statusSnap?.voice?.pipeline_mode === "realtime" ? "realtime" : "local";
  const realtimeNeedsAlibabaKey = !isDemoActive && !alibabaKeySet;
  const hasPendingCredentialEdits =
    Boolean(opencodeKeyInput.trim()) ||
    Boolean(alibabaKeyInput.trim()) ||
    workspaceIdInput.trim() !== (opencode?.workspace_id || "");
  const dlgSnap = statusSnap?.dialogue;
  const dlgLiveText =
    dlgSnap && dlgSnap.fsm_state !== "IDLE" && (dlgSnap.turn_count || 0) > 0
      ? `Ход #${dlgSnap.turn_count} · окно ${dlgSnap.follow_up_window_sec ?? dialogue.follow_up_base_sec}с`
      : dlgSnap?.last_close_reason || dialogue.mode;

  const services = statusSnap?.services || [];
  const servicesOkCount = services.filter((s) => s.status === "ok").length;
  const servicesNeedsAttention =
    authRequiredBanner ||
    (Boolean(opencode) &&
      (opencode?.authenticated === false || opencode?.connected === false) &&
      !isDemoActive);

  const dialogueModeShort =
    dialogue.mode === "continuous"
      ? "непрерывный"
      : dialogue.mode === "question_only"
        ? "вопросы"
        : "выкл";
  const voiceSubtitle = `${
    voiceMode === "realtime" ? "Qwen Omni Realtime" : "Локальный"
  } · диалог: ${dialogueModeShort}${rc?.enabled ? " · DSP" : ""}`;

  const servicesSubtitle = authRequiredBanner
    ? "Требуется токен оператора"
    : opencode && (opencode.authenticated === false || opencode.connected === false) && !isDemoActive
      ? "OpenCode: требуется настройка"
      : services.length > 0
        ? `${opencodeReady ? "OpenCode активен" : "OpenCode"} · ${servicesOkCount}/${services.length} сервисов`
        : "OpenCode, Bark и сервисы";

  const activeSectionTitle =
    SYSTEM_TABS.find((t) => t.value === subTab)?.label ?? "Система";

  const mobileMenuItems: Array<{
    value: SystemSubTab;
    label: string;
    subtitle: string;
    IconComp: React.ComponentType<{ className?: string; "aria-hidden"?: boolean }>;
    attention?: boolean;
  }> = [
    {
      value: "browser_cast",
      label: "Браузер & Cast",
      subtitle: "Chromium, noVNC и Google Cast",
      IconComp: MonitorPlay,
    },
    {
      value: "voice_audio",
      label: "Голос и Аудио",
      subtitle: voiceSubtitle,
      IconComp: AudioLines,
    },
    {
      value: "skills",
      label: "Скиллы",
      subtitle: skillsReloadRecommended
        ? "Требуется перезагрузка OpenCode"
        : "Библиотека и редактор скиллов",
      IconComp: FileText,
      attention: skillsReloadRecommended,
    },
    {
      value: "services_account",
      label: "Сервисы и Аккаунт",
      subtitle: servicesSubtitle,
      IconComp: ServerCog,
      attention: servicesNeedsAttention,
    },
    {
      value: "logs",
      label: "Логи",
      subtitle: "Поток логов ядра и сервисов",
      IconComp: Terminal,
    },
    {
      value: "docs",
      label: "Документация",
      subtitle: "Справочник engram.yaml и docs/",
      IconComp: BookOpen,
    },
  ];

  const isLogsFill = subTab === "logs" && !showMobileMenu;
  const mobileBarStyle: React.CSSProperties = {
    background: "var(--surface-panel)",
    borderColor: "var(--border-1)",
    boxShadow: "0 1px 0 rgba(255,255,255,0.65)",
    top: hasTopAlert ? "env(safe-area-inset-top)" : 0,
    paddingTop: hasTopAlert ? 0 : "env(safe-area-inset-top)",
  };

  return (
    <div
      className={
        isLogsFill
          ? "flex min-h-0 flex-1 flex-col gap-[var(--page-gap)] md:overflow-hidden"
          : "flex flex-col gap-[var(--page-gap)]"
      }
    >
      {/* Keep iOS status bar opaque during scroll when an alert strip sits above the sticky bar */}
      {isMobile && hasTopAlert && (
        <div
          aria-hidden="true"
          className="pointer-events-none fixed inset-x-0 top-0 z-30"
          style={{
            height: "env(safe-area-inset-top)",
            background: "var(--surface-panel)",
          }}
        />
      )}

      {/* Desktop Sub-navigation Folder Tabs (>= md) */}
      {!isMobile && (
        <div className={subTab === "logs" ? "shrink-0" : ""}>
          <Tabs
            value={subTab}
            onChange={(v) => handleSubTabChange(v as SystemSubTab)}
            tabs={SYSTEM_TABS}
          />
        </div>
      )}

      {/* Mobile iOS Drill-down Menu (< md) */}
      {showMobileMenu && (
        <>
          <div
            className="sticky z-30 -mx-[var(--page-gap)] shrink-0 border-b px-3 sm:-mx-6 sm:px-6"
            style={mobileBarStyle}
          >
            <div className="flex min-h-[44px] items-center justify-between gap-2">
              <h1 className="truncate text-[17px] font-bold tracking-tight text-[var(--text-1)]">
                Система
              </h1>
              {statusSnap?.station?.connected !== undefined && (
                <Badge tone={statusSnap.station.connected ? "positive" : "accent"} led>
                  {statusSnap.station.connected ? "В сети" : "Ожидание"}
                </Badge>
              )}
            </div>
          </div>

          <nav
            aria-label="Разделы системы"
            className="overflow-hidden rounded-[var(--card-radius)] border border-[var(--border-1)] bg-[var(--surface-raised)]"
            style={{ boxShadow: "var(--shadow-control)" }}
          >
            <div className="divide-y divide-[var(--border-hair)]">
              {mobileMenuItems.map(({ value, label, subtitle, IconComp, attention }) => (
                <button
                  key={value}
                  type="button"
                  onClick={() => handleOpenMobileSection(value)}
                  className="flex min-h-[56px] w-full cursor-pointer items-center gap-3 px-3.5 py-2.5 text-left transition-colors active:bg-[var(--surface-panel)]"
                >
                  <span
                    className="flex h-8 w-8 shrink-0 items-center justify-center rounded-[7px] border"
                    style={{
                      background: attention ? "var(--accent-tint)" : "var(--surface-panel)",
                      borderColor: attention ? "var(--signal-orange)" : "var(--border-hair)",
                      color: attention ? "var(--signal-orange)" : "var(--text-1)",
                    }}
                  >
                    <IconComp className="h-4 w-4" aria-hidden={true} />
                  </span>
                  <span className="min-w-0 flex-1">
                    <span className="block truncate text-[15px] leading-snug font-semibold text-[var(--text-1)]">
                      {label}
                    </span>
                    <span
                      className={`mt-0.5 block truncate text-xs ${
                        attention
                          ? "font-medium text-[var(--signal-orange)]"
                          : "text-[var(--text-3)]"
                      }`}
                    >
                      {subtitle}
                    </span>
                  </span>
                  <span className="flex shrink-0 items-center gap-2">
                    {attention && (
                      <span
                        className="h-2 w-2 rounded-full"
                        style={{ background: "var(--signal-orange)" }}
                        aria-label="Требуется внимание"
                      />
                    )}
                    <ChevronRight
                      className="h-4 w-4 text-[var(--text-3)]"
                      aria-hidden={true}
                    />
                  </span>
                </button>
              ))}
            </div>
          </nav>
        </>
      )}

      {/* Mobile iOS Detail Sticky Header (< md) */}
      {showMobileDetail && (
        <div
          className="sticky z-30 -mx-[var(--page-gap)] shrink-0 border-b sm:-mx-6"
          style={mobileBarStyle}
        >
          <div className="flex min-h-[44px] items-center gap-2 px-1.5 sm:px-4">
            <button
              type="button"
              onClick={handleBackToMobileMenu}
              className="inline-flex min-h-[44px] min-w-[44px] shrink-0 cursor-pointer items-center gap-0.5 rounded-[6px] px-2 text-sm font-medium text-[var(--signal-orange)] active:bg-[var(--surface-raised)]"
              aria-label="Назад к разделу Система"
            >
              <ChevronLeft className="-ml-1 h-5 w-5 shrink-0" aria-hidden={true} />
              <span>Система</span>
            </button>
            <span
              className="h-4 w-px shrink-0 bg-[var(--border-hair)]"
              aria-hidden="true"
            />
            <h1 className="min-w-0 flex-1 truncate pr-2 text-sm font-semibold text-[var(--text-1)]">
              {activeSectionTitle}
            </h1>
          </div>
        </div>
      )}

      {!showMobileMenu && subTab === "docs" && <DocsView />}

      {!showMobileMenu && subTab === "skills" && (
        <SkillsView
          demoMode={demoMode}
          onUnauthorized={onUnauthorized}
          onReloadRecommendedChange={onSkillsReloadRecommendedChange}
          onDirtyChange={onSkillsDirtyChange}
        />
      )}

      {!showMobileMenu && subTab === "browser_cast" && (
        <BrowserView
          demoMode={demoMode}
          isDemoActive={isDemoActive}
          onUnauthorized={onUnauthorized}
        />
      )}

      {!showMobileMenu && subTab === "logs" && (
        <LogsView
          demoMode={demoMode}
          isDemoActive={isDemoActive}
          token={token}
          onUnauthorized={onUnauthorized}
        />
      )}

      {!showMobileMenu && subTab === "voice_audio" && (
        <div className="grid grid-cols-1 gap-[var(--page-gap)] lg:grid-cols-2">
          {/* Voice & Continuous Dialogue */}
          <Card
            label="ГОЛОСОВОЙ КОНТУР"
            title="Режим и диалог"
            action={
              <Badge tone="ink">
                {voiceMode === "realtime" ? "Realtime" : "Локальный"}
              </Badge>
            }
          >
            <div className="space-y-2">
              <Segmented
                label="Пайплайн"
                value={voiceMode}
                onChange={(m) => void setVoiceMode(m as VoicePipelineMode)}
                options={[
                  { value: "local", label: "Локальный (STT + TTS)", disabled: isDemoActive },
                  {
                    value: "realtime",
                    label: "Qwen Omni Realtime (WebSocket)",
                    disabled: isDemoActive || realtimeNeedsAlibabaKey,
                    title: realtimeNeedsAlibabaKey
                      ? "Для включения голосового режима введите токен Alibaba в разделе «Сервисы и Аккаунт»"
                      : undefined,
                    tooltip: realtimeNeedsAlibabaKey ? (
                      <span>
                        Для включения голосового режима введите токен Alibaba в разделе{" "}
                        <button
                          type="button"
                          onClick={navigateToServicesAccount}
                          className="cursor-pointer font-semibold text-[var(--signal-orange)] underline underline-offset-2"
                        >
                          Сервисы и Аккаунт
                        </button>
                      </span>
                    ) : undefined,
                  },
                ]}
              />
              {realtimeNeedsAlibabaKey && (
                <div className="text-xs text-[var(--text-2)]">
                  Для включения голосового режима введите токен Alibaba в разделе{" "}
                  <button
                    type="button"
                    onClick={navigateToServicesAccount}
                    className="cursor-pointer font-semibold text-[var(--signal-orange)] underline underline-offset-2"
                  >
                    Сервисы и Аккаунт
                  </button>
                </div>
              )}
              <div className="text-xs text-[var(--text-3)]">
                Режим: {statusSnap?.voice?.pipeline_mode || "local"} · WebSocket:{" "}
                {statusSnap?.voice?.realtime_status || "inactive"}
              </div>
              {voiceFeedback && (
                <div className="text-xs font-medium text-[var(--signal-orange)]">
                  {voiceFeedback}
                </div>
              )}
            </div>

            <div className="space-y-2 border-t border-[var(--border-hair)] pt-3">
              <Slider
                width="100%"
                min={0.5}
                max={10.0}
                step={0.1}
                value={outputGain}
                disabled={isDemoActive}
                label="Громкость голоса"
                format={(v) => `${v.toFixed(1)}×`}
                onChange={(v) => {
                  outputGainDraggingRef.current = true;
                  setOutputGain(Math.round(v * 10) / 10);
                }}
                onCommit={(v) => void saveOutputGain(v)}
              />
              <div className="flex flex-wrap items-center justify-between gap-2 text-xs text-[var(--text-3)]">
                <span>
                  Усиление голоса (Realtime ×{outputGain.toFixed(1)}, локальный TTS ×
                  {(outputGain / 3.0).toFixed(2)}) · мягкий лимитер
                </span>
                {outputGainFeedback && (
                  <span
                    className={`font-medium ${
                      outputGainFeedbackError ? "text-[var(--negative)]" : "text-[var(--positive)]"
                    }`}
                    aria-live="polite"
                  >
                    {outputGainFeedback}
                  </span>
                )}
              </div>
            </div>

            <div className="space-y-3 border-t border-[var(--border-hair)] pt-3">
              <div className="flex items-center justify-between gap-2">
                <span className="text-sm font-semibold text-[var(--text-1)]">
                  Непрерывный диалог
                </span>
                <Badge tone="neutral">{dlgLiveText}</Badge>
              </div>

              <Segmented
                value={dialogue.mode}
                onChange={(mode) =>
                  void saveDialogue({
                    ...dialogue,
                    mode: mode as DialogueSettings["mode"],
                  })
                }
                options={[
                  { value: "continuous", label: "Непрерывный", disabled: isDemoActive },
                  { value: "question_only", label: "Только вопросы", disabled: isDemoActive },
                  { value: "off", label: "Выкл", disabled: isDemoActive },
                ]}
              />

              <div className="space-y-1">
                <div className="flex flex-wrap items-center justify-between gap-3">
                  <label
                    htmlFor={`${fieldIdPrefix}-dialogue-base-sec`}
                    className={`text-xs ${
                      dialogueBaseSecError ? "text-[var(--negative)]" : "text-[var(--text-2)]"
                    }`}
                  >
                    Базовое окно (сек)
                  </label>
                  <input
                    id={`${fieldIdPrefix}-dialogue-base-sec`}
                    type="number"
                    min={dialogue.follow_up_min_sec}
                    max={dialogue.follow_up_max_sec}
                    step={0.5}
                    disabled={isDemoActive}
                    value={dialogueBaseSecDraft}
                    aria-invalid={dialogueBaseSecError ? true : undefined}
                    aria-describedby={
                      dialogueBaseSecError
                        ? `${fieldIdPrefix}-dialogue-base-sec-err`
                        : undefined
                    }
                    onChange={(e) => {
                      const raw = e.target.value;
                      setDialogueBaseSecDraft(raw);
                      const parsed = parseNumericDraft(raw, "float");
                      if (parsed.ok) {
                        const clamped = Math.max(
                          dialogue.follow_up_min_sec,
                          Math.min(dialogue.follow_up_max_sec, parsed.value)
                        );
                        void saveDialogue({ ...dialogue, follow_up_base_sec: clamped });
                      }
                    }}
                    onBlur={() => {
                      if (dialogueBaseSecParsed.ok) {
                        setDialogueBaseSecDraft(String(dialogue.follow_up_base_sec));
                      }
                    }}
                    className="andeus-field tabular max-w-[96px]"
                  />
                </div>
                {dialogueBaseSecError && (
                  <span
                    id={`${fieldIdPrefix}-dialogue-base-sec-err`}
                    role="alert"
                    className="andeus-field-error text-right"
                  >
                    {dialogueBaseSecError}
                  </span>
                )}
              </div>

              <div className="flex flex-wrap items-center justify-between gap-3">
                <span className="text-xs text-[var(--text-2)]">Стиль закрытия</span>
                <Segmented
                  size="s"
                  value={dialogue.closing_ack_mode}
                  onChange={(closing_ack_mode) =>
                    void saveDialogue({
                      ...dialogue,
                      closing_ack_mode: closing_ack_mode as "brief" | "silent",
                    })
                  }
                  options={[
                    { value: "brief", label: "Лаконично", disabled: isDemoActive },
                    { value: "silent", label: "Тихо", disabled: isDemoActive },
                  ]}
                />
              </div>

              {dialogueFeedback && (
                <div className="text-xs text-[var(--text-3)]">{dialogueFeedback}</div>
              )}
            </div>

            <form
              onSubmit={saveDialogueTimings}
              className="space-y-2.5 border-t border-[var(--border-hair)] pt-3"
            >
              <div className="text-sm font-semibold text-[var(--text-1)]">
                Подтверждения и уведомления
              </div>
              <div className="grid grid-cols-1 gap-2.5 sm:grid-cols-3">
                <NumericField
                  id={`${fieldIdPrefix}-dialogue-approval-timeout`}
                  label="Таймаут подтверждения (с)"
                  min={5}
                  max={60}
                  step={1}
                  disabled={isDemoActive || dialogueTimingBusy}
                  value={dialogueApprovalSecDraft}
                  error={dialogueApprovalParsed.ok ? undefined : dialogueApprovalParsed.error}
                  className="min-w-0"
                  onChange={setDialogueApprovalSecDraft}
                />
                <NumericField
                  id={`${fieldIdPrefix}-dialogue-notify-idle`}
                  label="Пауза тишины уведомл. (с)"
                  min={0.5}
                  max={10}
                  step={0.5}
                  disabled={isDemoActive || dialogueTimingBusy}
                  value={dialogueNotifyIdleDraft}
                  error={dialogueNotifyIdleParsed.ok ? undefined : dialogueNotifyIdleParsed.error}
                  className="min-w-0"
                  onChange={setDialogueNotifyIdleDraft}
                />
                <NumericField
                  id={`${fieldIdPrefix}-dialogue-notify-coalesce`}
                  label="Окно объединения (с)"
                  min={0}
                  max={60}
                  step={1}
                  disabled={isDemoActive || dialogueTimingBusy}
                  value={dialogueNotifyCoalesceDraft}
                  error={
                    dialogueNotifyCoalesceParsed.ok
                      ? undefined
                      : dialogueNotifyCoalesceParsed.error
                  }
                  className="min-w-0"
                  onChange={setDialogueNotifyCoalesceDraft}
                />
              </div>
              <div className="flex flex-wrap items-center gap-3">
                <Button
                  type="submit"
                  variant="secondary"
                  size="s"
                  disabled={isDemoActive || dialogueTimingBusy || hasDialogueTimingErrors}
                >
                  {dialogueTimingBusy ? "Применение…" : "Применить"}
                </Button>
                {dialogueTimingFeedback && (
                  <span
                    className={`text-xs font-medium ${
                      dialogueTimingFeedbackError
                        ? "text-[var(--negative)]"
                        : "text-[var(--positive)]"
                    }`}
                    aria-live="polite"
                  >
                    {dialogueTimingFeedback}
                  </span>
                )}
              </div>
            </form>
          </Card>

          {/* Music Playback Mode & Music Assistant */}
          <Card
            label="АУДИО И МУЗЫКА"
            title="Воспроизведение и Music Assistant"
            action={
              <Badge
                tone={statusSnap?.media?.music_assistant_connected ? "positive" : "accent"}
                led
              >
                {statusSnap?.media?.music_assistant_connected ? "MA подключён" : "MA не подключён"}
              </Badge>
            }
          >
            <div className="space-y-3">
              <Segmented
                label="Способ воспроизведения"
                value={musicMode}
                onChange={(mode) => void updateMusicMode({ mode: mode as "link" | "browser" })}
                options={[
                  { value: "link", label: "Через ссылку (MA / yt-dlp)", disabled: isDemoActive },
                  { value: "browser", label: "Браузер (RDP)", disabled: isDemoActive },
                ]}
              />

              <Select
                label="Сервис по умолчанию (для браузера)"
                disabled={isDemoActive}
                value={musicService}
                options={[
                  { value: "youtube_music", label: "YouTube Music" },
                  { value: "yandex_music", label: "Яндекс Музыка" },
                  { value: "vk_music", label: "VK Музыка" },
                  { value: "youtube", label: "YouTube" },
                  { value: "auto", label: "Авто (по запросу)" },
                ]}
                onChange={(e) =>
                  void updateMusicMode({ browser_music_service: e.target.value })
                }
              />
              {musicFeedback && (
                <div className="text-xs text-[var(--text-3)]">{musicFeedback}</div>
              )}
            </div>

            <form
              onSubmit={saveMediaAudioSettings}
              className="space-y-2.5 border-t border-[var(--border-hair)] pt-3"
            >
              <div className="text-sm font-semibold text-[var(--text-1)]">
                Уровни громкости
              </div>
              <div className="grid grid-cols-1 gap-2.5 sm:grid-cols-2">
                <NumericField
                  id={`${fieldIdPrefix}-media-duck-volume`}
                  label="Приглушение при голосе (%)"
                  min={5}
                  max={80}
                  step={1}
                  disabled={isDemoActive || mediaAudioBusy}
                  value={mediaDuckVolumeDraft}
                  error={mediaDuckVolumeParsed.ok ? undefined : mediaDuckVolumeParsed.error}
                  className="min-w-0"
                  onChange={setMediaDuckVolumeDraft}
                />
                <NumericField
                  id={`${fieldIdPrefix}-media-radio-gain`}
                  label="Усиление радио MA (дБ)"
                  min={-20}
                  max={10}
                  step={0.5}
                  disabled={isDemoActive || mediaAudioBusy}
                  value={mediaRadioGainDraft}
                  error={mediaRadioGainParsed.ok ? undefined : mediaRadioGainParsed.error}
                  className="min-w-0"
                  onChange={setMediaRadioGainDraft}
                />
              </div>
              <div className="flex flex-wrap items-center gap-3">
                <Button
                  type="submit"
                  variant="secondary"
                  size="s"
                  disabled={isDemoActive || mediaAudioBusy || hasMediaAudioErrors}
                >
                  {mediaAudioBusy ? "Применение…" : "Применить"}
                </Button>
                {mediaAudioFeedback && (
                  <span
                    className={`text-xs font-medium ${
                      mediaAudioFeedbackError
                        ? "text-[var(--negative)]"
                        : "text-[var(--positive)]"
                    }`}
                    aria-live="polite"
                  >
                    {mediaAudioFeedback}
                  </span>
                )}
              </div>
            </form>

            {statusSnap?.media?.music_assistant_status && (
              <div className="border-t border-[var(--border-hair)] pt-3 text-xs text-[var(--text-3)]">
                Music Assistant: {statusSnap.media.music_assistant_status}
              </div>
            )}

            {!statusSnap?.media?.music_assistant_connected && !isDemoActive && (
              <form
                onSubmit={connectMa}
                className="space-y-2.5 border-t border-[var(--border-hair)] pt-3"
              >
                <Input
                  label="Логин Music Assistant"
                  value={maUser}
                  onChange={setMaUser}
                  autoComplete="username"
                  required
                />
                <Input
                  label="Пароль"
                  type="password"
                  value={maPass}
                  onChange={setMaPass}
                  autoComplete="current-password"
                  required
                />
                <div className="flex items-center gap-3">
                  <Button type="submit" variant="primary" size="s" disabled={maBusy}>
                    Подключить
                  </Button>
                  {maFeedback && (
                    <span className="text-xs text-[var(--text-3)]">{maFeedback}</span>
                  )}
                </div>
              </form>
            )}
          </Card>

          {/* Local Speech Pipeline Settings (VAD, STT, TTS) */}
          {voiceMode === "local" && (
            <div className="lg:col-span-2">
              <Card
                label="ЛОКАЛЬНЫЙ ПАЙПЛАЙН"
                title="Локальная речь (VAD, STT и TTS)"
              >
                <form onSubmit={saveLocalVoice} className="space-y-4">
                  {/* VAD */}
                  <div className="space-y-2.5">
                    <div className="text-sm font-semibold text-[var(--text-1)]">
                      VAD (обнаружение речи)
                    </div>

                    <div className="flex flex-wrap items-start gap-3">
                      <div className="min-w-[220px] flex-[2_1_220px] pt-2">
                        <Slider
                          width="100%"
                          min={0.05}
                          max={0.95}
                          step={0.05}
                          value={localVoice.vad.threshold}
                          disabled={isDemoActive || localVoiceBusy}
                          label="Порог уверенности VAD"
                          format={(v) => v.toFixed(2)}
                          onChange={(v) =>
                            setLocalVoice((prev) => ({
                              ...prev,
                              vad: {
                                ...prev.vad,
                                threshold: Math.round(v * 100) / 100,
                              },
                            }))
                          }
                        />
                      </div>

                      <NumericField
                        id={`${fieldIdPrefix}-vad-min-speech`}
                        label="Мин. длительность речи (мс)"
                        min={50}
                        max={1000}
                        step={10}
                        disabled={isDemoActive || localVoiceBusy}
                        value={localVoiceDrafts["vad.min_speech_ms"]}
                        error={localVoiceErrors["vad.min_speech_ms"]}
                        className="min-w-[115px] flex-[1_1_115px]"
                        onChange={(raw) =>
                          updateLocalVoiceNumber("vad.min_speech_ms", raw, (prev, v) => ({
                            ...prev,
                            vad: { ...prev.vad, min_speech_ms: v },
                          }))
                        }
                      />

                      <NumericField
                        id={`${fieldIdPrefix}-vad-silence-end`}
                        label="Пауза конца фразы (мс)"
                        min={200}
                        max={2500}
                        step={50}
                        disabled={isDemoActive || localVoiceBusy}
                        value={localVoiceDrafts["vad.silence_end_ms"]}
                        error={localVoiceErrors["vad.silence_end_ms"]}
                        className="min-w-[115px] flex-[1_1_115px]"
                        onChange={(raw) =>
                          updateLocalVoiceNumber("vad.silence_end_ms", raw, (prev, v) => ({
                            ...prev,
                            vad: { ...prev.vad, silence_end_ms: v },
                          }))
                        }
                      />

                      <NumericField
                        id={`${fieldIdPrefix}-vad-no-speech`}
                        label="Таймаут тишины (с)"
                        min={1}
                        max={20}
                        step={0.5}
                        disabled={isDemoActive || localVoiceBusy}
                        value={localVoiceDrafts["vad.no_speech_timeout_sec"]}
                        error={localVoiceErrors["vad.no_speech_timeout_sec"]}
                        className="min-w-[115px] flex-[1_1_115px]"
                        onChange={(raw) =>
                          updateLocalVoiceNumber(
                            "vad.no_speech_timeout_sec",
                            raw,
                            (prev, v) => ({
                              ...prev,
                              vad: { ...prev.vad, no_speech_timeout_sec: v },
                            })
                          )
                        }
                      />

                      <NumericField
                        id={`${fieldIdPrefix}-vad-max-utterance`}
                        label="Макс. длина фразы (с)"
                        min={5}
                        max={120}
                        step={1}
                        disabled={isDemoActive || localVoiceBusy}
                        value={localVoiceDrafts["vad.max_utterance_sec"]}
                        error={localVoiceErrors["vad.max_utterance_sec"]}
                        className="min-w-[115px] flex-[1_1_115px]"
                        onChange={(raw) =>
                          updateLocalVoiceNumber("vad.max_utterance_sec", raw, (prev, v) => ({
                            ...prev,
                            vad: { ...prev.vad, max_utterance_sec: v },
                          }))
                        }
                      />
                    </div>

                    <div className="text-xs text-[var(--text-3)]">
                      Ниже — выше чувствительность к тихой речи; выше — меньше ложных срабатываний на шум.
                    </div>
                  </div>

                  {/* STT */}
                  <div className="space-y-3 border-t border-[var(--border-hair)] pt-3">
                    <div className="text-sm font-semibold text-[var(--text-1)]">
                      STT (голос в текст)
                    </div>
                    <div className="grid grid-cols-1 gap-3 sm:grid-cols-3">
                      <Select
                        label="Движок"
                        disabled={isDemoActive || localVoiceBusy}
                        value={localVoice.stt.engine}
                        options={[
                          { value: "gigaam_onnx", label: "GigaAM ONNX (gigaam_onnx)" },
                          { value: "faster_whisper", label: "Faster-Whisper (faster_whisper)" },
                        ]}
                        onChange={(e) =>
                          setLocalVoice((prev) => ({
                            ...prev,
                            stt: {
                              ...prev.stt,
                              engine: e.target.value as VoiceLocalSettings["stt"]["engine"],
                            },
                          }))
                        }
                      />
                      <Input
                        label="Модель"
                        value={localVoice.stt.model}
                        disabled={isDemoActive || localVoiceBusy}
                        placeholder="v4_e2e_ctc"
                        onChange={(val) =>
                          setLocalVoice((prev) => ({
                            ...prev,
                            stt: { ...prev.stt, model: val },
                          }))
                        }
                      />
                      <Select
                        label="Квантование"
                        disabled={isDemoActive || localVoiceBusy}
                        value={localVoice.stt.quantization}
                        options={[
                          { value: "int8", label: "int8 (быстрее на CPU)" },
                          { value: "none", label: "none (без квантования)" },
                        ]}
                        onChange={(e) =>
                          setLocalVoice((prev) => ({
                            ...prev,
                            stt: {
                              ...prev.stt,
                              quantization: e.target.value as VoiceLocalSettings["stt"]["quantization"],
                            },
                          }))
                        }
                      />
                    </div>
                  </div>

                  {/* TTS */}
                  <div className="space-y-3 border-t border-[var(--border-hair)] pt-3">
                    <div className="text-sm font-semibold text-[var(--text-1)]">
                      TTS (текст в голос)
                    </div>
                    <div className="flex flex-wrap items-end gap-3">
                      <div className="min-w-[170px] flex-[1_1_170px]">
                        <Select
                          label="Движок"
                          disabled={isDemoActive || localVoiceBusy}
                          value={localVoice.tts.engine}
                          options={[
                            { value: "supertonic", label: "Supertonic 3 (supertonic)" },
                            { value: "silero", label: "Silero (silero)" },
                            { value: "piper", label: "Piper (piper)" },
                          ]}
                          onChange={(e) =>
                            setLocalVoice((prev) => ({
                              ...prev,
                              tts: {
                                ...prev.tts,
                                engine: e.target.value as VoiceLocalSettings["tts"]["engine"],
                              },
                            }))
                          }
                        />
                      </div>

                      {localVoice.tts.engine === "supertonic" && (
                        <div className="min-w-[130px] flex-[1_1_130px]">
                          <Select
                            label="Голос"
                            disabled={isDemoActive || localVoiceBusy}
                            value={localVoice.tts.voice}
                            options={SUPERTONIC_VOICE_OPTIONS.map((v) => ({ value: v, label: v }))}
                            onChange={(e) =>
                              setLocalVoice((prev) => ({
                                ...prev,
                                tts: {
                                  ...prev.tts,
                                  voice: e.target.value as VoiceLocalSettings["tts"]["voice"],
                                },
                              }))
                            }
                          />
                        </div>
                      )}

                      {localVoice.tts.engine === "silero" && (
                        <div className="min-w-[130px] flex-[1_1_130px]">
                          <Select
                            label="Диктор"
                            disabled={isDemoActive || localVoiceBusy}
                            value={localVoice.tts.speaker}
                            options={[
                              ...SILERO_SPEAKER_OPTIONS.map((sp) => ({ value: sp, label: sp })),
                              ...(!SILERO_SPEAKER_OPTIONS.includes(
                                localVoice.tts.speaker as (typeof SILERO_SPEAKER_OPTIONS)[number]
                              ) && localVoice.tts.speaker
                                ? [{ value: localVoice.tts.speaker, label: localVoice.tts.speaker }]
                                : []),
                            ]}
                            onChange={(e) =>
                              setLocalVoice((prev) => ({
                                ...prev,
                                tts: { ...prev.tts, speaker: e.target.value },
                              }))
                            }
                          />
                        </div>
                      )}

                      {localVoice.tts.engine === "piper" && (
                        <div className="min-w-[160px] flex-[1_1_160px]">
                          <Input
                            label="Диктор / модель"
                            value={localVoice.tts.speaker}
                            disabled={isDemoActive || localVoiceBusy}
                            placeholder="ru_RU-dmitri-medium"
                            onChange={(val) =>
                              setLocalVoice((prev) => ({
                                ...prev,
                                tts: { ...prev.tts, speaker: val },
                              }))
                            }
                          />
                        </div>
                      )}

                      <div className="min-w-[200px] flex-[1.4_1_200px]">
                        <Select
                          label="Нормализация текста"
                          disabled={isDemoActive || localVoiceBusy}
                          value={localVoice.tts.normalization}
                          options={[
                            { value: "none", label: "Не делать нормализацию" },
                            { value: "tts", label: "Делать для TTS" },
                            { value: "chat_and_tts", label: "Делать и в чате и для TTS" },
                          ]}
                          onChange={(e) =>
                            setLocalVoice((prev) => ({
                              ...prev,
                              tts: {
                                ...prev.tts,
                                normalization: e.target.value as VoiceLocalSettings["tts"]["normalization"],
                              },
                            }))
                          }
                        />
                      </div>
                    </div>

                    {localVoice.tts.engine === "supertonic" && (
                      <div className="flex flex-wrap items-end gap-4">
                        <div className="min-w-[200px] flex-[1_1_200px]">
                          <Slider
                            width="100%"
                            min={0.7}
                            max={2.0}
                            step={0.05}
                            value={localVoice.tts.speed}
                            disabled={isDemoActive || localVoiceBusy}
                            label="Скорость"
                            format={(v) => `${v.toFixed(2)}×`}
                            onChange={(v) =>
                              setLocalVoice((prev) => ({
                                ...prev,
                                tts: {
                                  ...prev.tts,
                                  speed: Math.round(v * 100) / 100,
                                },
                              }))
                            }
                          />
                        </div>
                        <div className="min-w-[200px] flex-[1_1_200px]">
                          <Slider
                            width="100%"
                            min={1}
                            max={Math.max(20, localVoice.tts.steps)}
                            step={1}
                            value={localVoice.tts.steps}
                            disabled={isDemoActive || localVoiceBusy}
                            label="Шаги качества"
                            format={(v) => `${Math.round(v)}`}
                            onChange={(v) =>
                              setLocalVoice((prev) => ({
                                ...prev,
                                tts: { ...prev.tts, steps: Math.round(v) },
                              }))
                            }
                          />
                        </div>
                      </div>
                    )}
                    {/* TTS Buffer, Chunking & Silence Trim */}
                    <div className="space-y-2.5 border-t border-[var(--border-hair)] pt-3">
                      <div className="text-sm font-semibold text-[var(--text-1)]">
                        Буфер, нарезка и обрезка тишины TTS
                      </div>

                      <div className="flex flex-wrap items-start gap-3">
                        <NumericField
                          id={`${fieldIdPrefix}-chunk-first-chars`}
                          label="1-й кусок (симв.)"
                          min={10}
                          max={150}
                          step={1}
                          disabled={isDemoActive || localVoiceBusy}
                          value={localVoiceDrafts["tts.chunker.min_first_chars"]}
                          error={localVoiceErrors["tts.chunker.min_first_chars"]}
                          className="min-w-[120px] flex-[1_1_120px]"
                          onChange={(raw) =>
                            updateLocalVoiceNumber(
                              "tts.chunker.min_first_chars",
                              raw,
                              (prev, v) => ({
                                ...prev,
                                tts: {
                                  ...prev.tts,
                                  chunker: { ...prev.tts.chunker, min_first_chars: v },
                                },
                              })
                            )
                          }
                        />

                        <NumericField
                          id={`${fieldIdPrefix}-chunk-first-words`}
                          label="1-й кусок (слов)"
                          min={1}
                          max={12}
                          step={1}
                          disabled={isDemoActive || localVoiceBusy}
                          value={localVoiceDrafts["tts.chunker.min_first_words"]}
                          error={localVoiceErrors["tts.chunker.min_first_words"]}
                          className="min-w-[120px] flex-[1_1_120px]"
                          onChange={(raw) =>
                            updateLocalVoiceNumber(
                              "tts.chunker.min_first_words",
                              raw,
                              (prev, v) => ({
                                ...prev,
                                tts: {
                                  ...prev.tts,
                                  chunker: { ...prev.tts.chunker, min_first_words: v },
                                },
                              })
                            )
                          }
                        />

                        <NumericField
                          id={`${fieldIdPrefix}-chunk-next-chars`}
                          label="След. куски (симв.)"
                          min={10}
                          max={250}
                          step={1}
                          disabled={isDemoActive || localVoiceBusy}
                          value={localVoiceDrafts["tts.chunker.min_next_chars"]}
                          error={localVoiceErrors["tts.chunker.min_next_chars"]}
                          className="min-w-[120px] flex-[1_1_120px]"
                          onChange={(raw) =>
                            updateLocalVoiceNumber(
                              "tts.chunker.min_next_chars",
                              raw,
                              (prev, v) => ({
                                ...prev,
                                tts: {
                                  ...prev.tts,
                                  chunker: { ...prev.tts.chunker, min_next_chars: v },
                                },
                              })
                            )
                          }
                        />

                        <NumericField
                          id={`${fieldIdPrefix}-chunk-clause-split`}
                          label="Разрыв фразы (симв.)"
                          min={30}
                          max={350}
                          step={1}
                          disabled={isDemoActive || localVoiceBusy}
                          value={localVoiceDrafts["tts.chunker.clause_split_chars"]}
                          error={localVoiceErrors["tts.chunker.clause_split_chars"]}
                          className="min-w-[120px] flex-[1_1_120px]"
                          onChange={(raw) =>
                            updateLocalVoiceNumber(
                              "tts.chunker.clause_split_chars",
                              raw,
                              (prev, v) => ({
                                ...prev,
                                tts: {
                                  ...prev.tts,
                                  chunker: { ...prev.tts.chunker, clause_split_chars: v },
                                },
                              })
                            )
                          }
                        />

                        <NumericField
                          id={`${fieldIdPrefix}-chunk-short-msg`}
                          label="Без нарезки до (симв.)"
                          min={20}
                          max={300}
                          step={1}
                          disabled={isDemoActive || localVoiceBusy}
                          value={localVoiceDrafts["tts.chunker.short_message_max_chars"]}
                          error={localVoiceErrors["tts.chunker.short_message_max_chars"]}
                          className="min-w-[120px] flex-[1_1_120px]"
                          onChange={(raw) =>
                            updateLocalVoiceNumber(
                              "tts.chunker.short_message_max_chars",
                              raw,
                              (prev, v) => ({
                                ...prev,
                                tts: {
                                  ...prev.tts,
                                  chunker: { ...prev.tts.chunker, short_message_max_chars: v },
                                },
                              })
                            )
                          }
                        />

                        <NumericField
                          id={`${fieldIdPrefix}-trim-lead`}
                          label="Тишина нач. (мс)"
                          min={0}
                          max={200}
                          step={1}
                          disabled={isDemoActive || localVoiceBusy}
                          value={localVoiceDrafts["tts.silence_trim.lead_pad_ms"]}
                          error={localVoiceErrors["tts.silence_trim.lead_pad_ms"]}
                          className="min-w-[115px] flex-[1_1_115px]"
                          onChange={(raw) =>
                            updateLocalVoiceNumber(
                              "tts.silence_trim.lead_pad_ms",
                              raw,
                              (prev, v) => ({
                                ...prev,
                                tts: {
                                  ...prev.tts,
                                  silence_trim: { ...prev.tts.silence_trim, lead_pad_ms: v },
                                },
                              })
                            )
                          }
                        />

                        <NumericField
                          id={`${fieldIdPrefix}-trim-trail`}
                          label="Тишина кон. (мс)"
                          min={0}
                          max={300}
                          step={1}
                          disabled={isDemoActive || localVoiceBusy}
                          value={localVoiceDrafts["tts.silence_trim.trail_pad_ms"]}
                          error={localVoiceErrors["tts.silence_trim.trail_pad_ms"]}
                          className="min-w-[115px] flex-[1_1_115px]"
                          onChange={(raw) =>
                            updateLocalVoiceNumber(
                              "tts.silence_trim.trail_pad_ms",
                              raw,
                              (prev, v) => ({
                                ...prev,
                                tts: {
                                  ...prev.tts,
                                  silence_trim: { ...prev.tts.silence_trim, trail_pad_ms: v },
                                },
                              })
                            )
                          }
                        />

                        <NumericField
                          id={`${fieldIdPrefix}-trim-fade`}
                          label="Fade (мс)"
                          min={0}
                          max={50}
                          step={1}
                          disabled={isDemoActive || localVoiceBusy}
                          value={localVoiceDrafts["tts.silence_trim.fade_ms"]}
                          error={localVoiceErrors["tts.silence_trim.fade_ms"]}
                          className="min-w-[100px] flex-[1_1_100px]"
                          onChange={(raw) =>
                            updateLocalVoiceNumber(
                              "tts.silence_trim.fade_ms",
                              raw,
                              (prev, v) => ({
                                ...prev,
                                tts: {
                                  ...prev.tts,
                                  silence_trim: { ...prev.tts.silence_trim, fade_ms: v },
                                },
                              })
                            )
                          }
                        />

                        <NumericField
                          id={`${fieldIdPrefix}-trim-threshold`}
                          label="Порог тишины"
                          min={0.001}
                          max={0.1}
                          step={0.001}
                          disabled={isDemoActive || localVoiceBusy}
                          value={localVoiceDrafts["tts.silence_trim.threshold"]}
                          error={localVoiceErrors["tts.silence_trim.threshold"]}
                          className="min-w-[115px] flex-[1_1_115px]"
                          onChange={(raw) =>
                            updateLocalVoiceNumber(
                              "tts.silence_trim.threshold",
                              raw,
                              (prev, v) => ({
                                ...prev,
                                tts: {
                                  ...prev.tts,
                                  silence_trim: { ...prev.tts.silence_trim, threshold: v },
                                },
                              })
                            )
                          }
                        />
                      </div>

                      <div className="text-xs text-[var(--text-3)]">
                        Меньше значения нарезки — быстрее первый звук; меньше тишина в начале/конце — плотнее стыки между кусками. Применяется сразу.
                      </div>
                    </div>
                  </div>

                  {/* Save */}
                  <div className="flex flex-wrap items-center gap-3 border-t border-[var(--border-hair)] pt-3">
                    <Button
                      type="submit"
                      variant="primary"
                      size="s"
                      disabled={isDemoActive || localVoiceBusy || hasLocalVoiceErrors}
                    >
                      {localVoiceBusy ? "Сохранение…" : "Сохранить"}
                    </Button>
                    {localVoiceFeedback && (
                      <span
                        className={`text-xs font-medium ${
                          localVoiceFeedbackError
                            ? "text-[var(--negative)]"
                            : "text-[var(--positive)]"
                        }`}
                        aria-live="polite"
                      >
                        {localVoiceFeedback}
                      </span>
                    )}
                  </div>
                </form>
              </Card>
            </div>
          )}

          {/* Room Correction (CamillaDSP) */}
          <div className="lg:col-span-2">
            <Card
              label="CAMILLADSP"
              title="Коррекция комнаты и выравнивание"
              action={
                <Badge
                  tone={
                    rc?.calibrating
                      ? "accent"
                      : rc?.enabled
                        ? "positive"
                        : rc?.available
                          ? "neutral"
                          : "negative"
                  }
                  led
                >
                  {rc?.calibrating
                    ? "Калибровка…"
                    : rc?.enabled
                      ? "Активна"
                      : rc?.calibrated
                        ? "Выключена"
                        : rc?.available
                          ? "Не откалибрована"
                          : "Недоступно"}
                </Badge>
              }
            >
              <div className="flex flex-wrap items-center justify-between gap-4">
                <Switch
                  label="Включить DSP-коррекцию"
                  checked={Boolean(rc?.enabled)}
                  disabled={
                    isDemoActive ||
                    !rc?.available ||
                    !rc?.calibrated ||
                    rc?.calibrating ||
                    rcBusy
                  }
                  onChange={(v) => void toggleRc(v)}
                />

                <div className="flex flex-wrap items-center gap-3">
                  <span className="text-xs text-[var(--text-3)]">
                    ~30 сек тестовый звук, ассистент на паузе
                  </span>
                  <Button
                    variant="primary"
                    size="m"
                    disabled={isDemoActive || !rc?.available || rc?.calibrating || rcBusy}
                    onClick={() => void startCalibration()}
                  >
                    Откалибровать комнату
                  </Button>
                </div>
              </div>

              {rc?.calibrated && (
                <div className="tabular text-xs text-[var(--text-3)]">
                  Калибровка: {rc.calibrated_at || "—"}
                  {typeof rc.preamp_db === "number"
                    ? ` · Preamp: ${rc.preamp_db.toFixed(1)} дБ`
                    : ""}
                </div>
              )}

              {rc?.bands && rc.bands.length > 0 && (
                <div className="grid grid-cols-3 gap-2 sm:grid-cols-6">
                  {rc.bands.map((b, i) => (
                    <Metric
                      key={i}
                      label={`${Math.round(b.freq_hz)} Гц`}
                      value={`${b.gain_db >= 0 ? "+" : ""}${b.gain_db.toFixed(1)} дБ`}
                    />
                  ))}
                </div>
              )}

              {/* Loudness Leveling (CamillaDSP 2-stage Compressor, independent of Room EQ) */}
              <div className="space-y-3 border-t border-[var(--border-hair)] pt-4">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div>
                    <div className="text-sm font-semibold text-[var(--text-1)]">
                      Выравнивание громкости
                    </div>
                    <div className="text-xs text-[var(--text-3)]">
                      0 мс доп. задержки · действует на весь звук колонки и паузится при диалоге
                    </div>
                  </div>
                  <Badge tone={levelingDraft > 0 ? "positive" : "neutral"} led>
                    {formatLevelingLabel(levelingDraft)}
                  </Badge>
                </div>

                <Slider
                  width="100%"
                  min={0}
                  max={100}
                  step={5}
                  value={levelingDraft}
                  disabled={isDemoActive || !rc?.available || rc?.calibrating || rcBusy}
                  label="Глубина выравнивания"
                  format={(v) => `${Math.round(v)}%`}
                  onChange={(v) => {
                    levelingDraggingRef.current = true;
                    setLevelingDraft(Math.round(v));
                  }}
                  onCommit={(v) => void saveLeveling(v)}
                />

                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div className="flex flex-wrap items-center gap-2">
                    {[
                      { label: "Выкл", value: 0 },
                      { label: "Мягко · 35%", value: 35 },
                      { label: "Баланс · 65%", value: 65 },
                      { label: "Ночь · 100%", value: 100 },
                    ].map((preset) => (
                      <Button
                        key={preset.value}
                        size="s"
                        variant={levelingDraft === preset.value ? "primary" : "secondary"}
                        disabled={isDemoActive || !rc?.available || rc?.calibrating || rcBusy}
                        onClick={() => void saveLeveling(preset.value)}
                      >
                        {preset.label}
                      </Button>
                    ))}
                  </div>
                  {levelingFeedback && (
                    <span className="text-xs text-[var(--text-3)]">{levelingFeedback}</span>
                  )}
                </div>
              </div>

              {rc?.last_error && (
                <div className="rounded-[4px] border border-[var(--negative)] bg-[var(--negative-tint)] p-3 text-xs text-[var(--negative)]">
                  {rc.last_error}
                </div>
              )}
            </Card>
          </div>
        </div>
      )}

      {!showMobileMenu && subTab === "services_account" && (
        <div className="grid grid-cols-1 items-start gap-[var(--page-gap)] lg:grid-cols-2">
          {/* Left column: OpenCode Status, Bark Push Notifications, and Site Credentials Vault */}
          <div className="flex flex-col gap-[var(--page-gap)]">
            {/* OpenCode (Qwen Omni) Status, Reload & Operator Token */}
            <Card
            label="ДОСТУП И АВТОРИЗАЦИЯ"
            title="OpenCode (Qwen Omni)"
            action={
              <Badge tone={opencodeReady ? "positive" : "accent"} led>
                {opencodeReady
                  ? "Подключён"
                  : opencode?.authenticated === false
                    ? "Нет API-ключа"
                    : "Не подключён"}
              </Badge>
            }
          >
            <div className="space-y-1.5 rounded-[6px] border border-[var(--border-hair)] bg-[var(--surface-panel)] p-3 text-xs text-[var(--text-2)]">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <span className="text-[var(--text-3)]">Статус</span>
                <span className="font-medium text-[var(--text-1)]">
                  {opencode?.status || (opencodeReady ? "ready" : "offline")}
                  {opencode?.account ? ` · ${opencode.account}` : ""}
                </span>
              </div>
              <div className="flex flex-wrap items-center justify-between gap-2">
                <span className="text-[var(--text-3)]">Авторизация</span>
                <span className="font-medium text-[var(--text-1)]">
                  {opencode?.authenticated
                    ? "API-ключ активен (engram.yaml)"
                    : "API-ключ не настроен"}
                </span>
              </div>
              <div className="flex flex-wrap items-center justify-between gap-2">
                <span className="text-[var(--text-3)]">Провайдер</span>
                <span className="font-mono text-[var(--text-1)]">
                  {opencode?.provider || "—"}
                </span>
              </div>
              <div className="flex flex-wrap items-center justify-between gap-2">
                <span className="text-[var(--text-3)]">Рабочая модель</span>
                <span className="font-mono text-[var(--text-1)]">
                  {opencode?.working_model || "—"}
                </span>
              </div>
              <div className="flex flex-wrap items-center justify-between gap-2">
                <span className="text-[var(--text-3)]">Realtime-модель</span>
                <span className="font-mono text-[var(--text-1)]">
                  {opencode?.realtime_model || "—"}
                </span>
              </div>
              <div className="flex flex-wrap items-center justify-between gap-2">
                <span className="text-[var(--text-3)]">Параметры</span>
                <span className="font-mono text-[var(--text-1)]">
                  reasoning: {opencode?.reasoning_effort || "low"} · tool_choice:{" "}
                  {opencode?.tool_choice || "auto"}
                </span>
              </div>
            </div>

            {isDemoActive && (
              <div className="text-xs font-medium text-[var(--signal-orange)]">
                Недоступно в демо-режиме
              </div>
            )}

            {opencodeErr && (
              <div className="rounded-[4px] border border-[var(--negative)] bg-[var(--negative-tint)] p-3 text-xs text-[var(--negative)]">
                {opencodeErr}
              </div>
            )}

            {opencodeFeedback && (
              <div className="text-xs font-medium text-[var(--positive)]" aria-live="polite">
                {opencodeFeedback}
              </div>
            )}

            <div>
              <Button
                variant="primary"
                size="m"
                icon="reload"
                disabled={isDemoActive || opencodeReloading}
                onClick={() => void reloadOpencode()}
              >
                {opencodeReloading ? "Перезагрузка…" : "Перезагрузить OpenCode"}
              </Button>
            </div>

            <form
              onSubmit={handleCredentialsSubmit}
              className="space-y-3 border-t border-[var(--border-hair)] pt-3"
              autoComplete="off"
            >
              <div className="text-xs font-semibold uppercase tracking-wide text-[var(--text-2)]">
                API-ключи провайдеров
              </div>

              <div className="space-y-1.5 rounded-[6px] border border-[var(--border-hair)] bg-[var(--surface-panel)] p-3">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <span className="text-xs font-semibold text-[var(--text-1)]">
                    Токен OpenCode
                  </span>
                  <div className="flex items-center gap-2">
                    <Badge tone={opencodeKeySet ? "positive" : "accent"} led>
                      {opencodeKeySet ? "Задан" : "Не задан"}
                    </Badge>
                    {opencodeKeySet && (
                      <Button
                        type="button"
                        variant="secondary"
                        size="s"
                        disabled={isDemoActive || credsBusy}
                        onClick={() => void saveCredentials({ opencode_api_key: "" })}
                      >
                        Очистить
                      </Button>
                    )}
                  </div>
                </div>
                <Input
                  label="Токен OpenCode (opencode.api_key)"
                  type="password"
                  value={opencodeKeyInput}
                  onChange={setOpencodeKeyInput}
                  placeholder={
                    opencodeKeySet
                      ? "•••••••• (введите новый, чтобы заменить)"
                      : "Введите API-ключ для OpenCode"
                  }
                  hint="Сохраняется в engram.yaml (opencode.api_key)"
                  disabled={isDemoActive || credsBusy}
                  autoComplete="off"
                />
              </div>

              <div className="space-y-2 rounded-[6px] border border-[var(--border-hair)] bg-[var(--surface-panel)] p-3">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div className="min-w-0">
                    <div className="text-xs font-semibold text-[var(--text-1)]">
                      Токен Alibaba Cloud (Qwen Realtime)
                    </div>
                    <div className="text-[11px] text-[var(--text-3)]">
                      Опционально — нужен только для голосового режима (Realtime)
                    </div>
                  </div>
                  <div className="flex items-center gap-2">
                    <Badge tone={alibabaKeySet ? "positive" : "neutral"} led>
                      {alibabaKeySet ? "Задан" : "Не задан"}
                    </Badge>
                    {alibabaKeySet && (
                      <Button
                        type="button"
                        variant="secondary"
                        size="s"
                        disabled={isDemoActive || credsBusy}
                        onClick={() => void saveCredentials({ alibaba_api_key: "" })}
                      >
                        Очистить
                      </Button>
                    )}
                  </div>
                </div>
                <Input
                  label="Токен Alibaba Cloud (voice.realtime.api_key)"
                  type="password"
                  value={alibabaKeyInput}
                  onChange={setAlibabaKeyInput}
                  placeholder={
                    alibabaKeySet
                      ? "•••••••• (введите новый, чтобы заменить)"
                      : "Введите API-ключ Alibaba Cloud (Model Studio)"
                  }
                  hint="Опционально — нужен только для голосового режима (Realtime); сохраняется в engram.yaml"
                  disabled={isDemoActive || credsBusy}
                  autoComplete="off"
                />
                <Input
                  label="Workspace ID (опционально, Model Studio)"
                  type="text"
                  value={workspaceIdInput}
                  onChange={(val) => {
                    workspaceDirtyRef.current = true;
                    setWorkspaceIdInput(val);
                  }}
                  placeholder="Например: ws-xxxxxxxx"
                  hint="Несекретный идентификатор рабочего пространства (opencode.workspace_id)"
                  disabled={isDemoActive || credsBusy}
                  autoComplete="off"
                />
              </div>

              <div className="flex flex-wrap items-center gap-2">
                <Button
                  type="submit"
                  variant="primary"
                  size="s"
                  disabled={isDemoActive || credsBusy || !hasPendingCredentialEdits}
                >
                  {credsBusy ? "Сохранение…" : "Сохранить"}
                </Button>
                {credsFeedback && (
                  <span
                    className={`text-xs font-medium ${
                      credsFeedbackError ? "text-[var(--negative)]" : "text-[var(--positive)]"
                    }`}
                    aria-live="polite"
                  >
                    {credsFeedback}
                  </span>
                )}
              </div>
            </form>

            <form
              onSubmit={saveOpencodeSettings}
              className="space-y-2.5 border-t border-[var(--border-hair)] pt-3"
            >
              <div className="text-xs font-semibold uppercase tracking-wide text-[var(--text-2)]">
                Индикация инструментов
              </div>
              <div className="flex flex-wrap items-end gap-3">
                <NumericField
                  id={`${fieldIdPrefix}-opencode-tool-progress`}
                  label="Задержка статуса инструмента (с)"
                  min={1}
                  max={15}
                  step={0.5}
                  disabled={isDemoActive || opencodeSettingsBusy}
                  value={opencodeToolProgressDraft}
                  error={
                    opencodeToolProgressParsed.ok
                      ? undefined
                      : opencodeToolProgressParsed.error
                  }
                  className="min-w-[180px] flex-1"
                  onChange={setOpencodeToolProgressDraft}
                />
                <Button
                  type="submit"
                  variant="secondary"
                  size="s"
                  disabled={
                    isDemoActive || opencodeSettingsBusy || !opencodeToolProgressParsed.ok
                  }
                >
                  {opencodeSettingsBusy ? "Применение…" : "Применить"}
                </Button>
              </div>
              {opencodeSettingsFeedback && (
                <div
                  className={`text-xs font-medium ${
                    opencodeSettingsFeedbackError
                      ? "text-[var(--negative)]"
                      : "text-[var(--positive)]"
                  }`}
                  aria-live="polite"
                >
                  {opencodeSettingsFeedback}
                </div>
              )}
            </form>
          </Card>

            {/* Browser Session Admin Token (distinct from YAML-persisted API keys) */}
            <Card
              label="СЕССИЯ БРАУЗЕРА"
              title="Токен оператора (ENGRAM_ADMIN_TOKEN)"
              action={
                <Badge tone={token ? "positive" : "neutral"} led>
                  {token ? "В сессии" : "Не задан"}
                </Badge>
              }
            >
              <div className="space-y-2.5">
                <Input
                  label="Bearer-токен оператора (sessionStorage)"
                  type="password"
                  value={tokenInput}
                  onChange={setTokenInput}
                  placeholder="Введите ENGRAM_ADMIN_TOKEN"
                  hint="Хранится только в sessionStorage браузера для доступа к API; не записывается в engram.yaml"
                  autoComplete="off"
                />
                <div className="flex items-center gap-2">
                  <Button
                    variant="primary"
                    size="s"
                    onClick={() => onSaveToken(tokenInput)}
                  >
                    Сохранить в сессии
                  </Button>
                  <Button
                    variant="secondary"
                    size="s"
                    onClick={() => {
                      setTokenInput("");
                      onSaveToken("");
                    }}
                  >
                    Очистить
                  </Button>
                </div>
                {authFeedback && (
                  <div className="text-xs font-medium text-[var(--signal-orange)]" aria-live="polite">
                    {authFeedback}
                  </div>
                )}
              </div>
            </Card>

            {/* Bark iPhone/Phone Push Notifications */}
            <Card
              label="УВЕДОМЛЕНИЯ"
              title="Пуш-уведомления (Bark)"
              action={
                <Badge tone={barkConfigured ? "positive" : "neutral"} led>
                  {barkConfigured ? "Настроен" : "Не настроен"}
                </Badge>
              }
            >
              <form
                onSubmit={(e) => {
                  e.preventDefault();
                  if (barkKeyInput.trim()) void saveBarkKey(barkKeyInput);
                }}
                className="space-y-2.5"
                autoComplete="off"
              >
                <Input
                  label="Bark Device Key"
                  type="password"
                  value={barkKeyInput}
                  onChange={setBarkKeyInput}
                  placeholder={
                    barkConfigured
                      ? "•••••••• (введите новый, чтобы заменить)"
                      : "Ключ устройства из приложения Bark"
                  }
                  hint={
                    barkServerUrl
                      ? `Сервер: ${barkServerUrl} (прокси /bark)`
                      : "Скопируйте ключ устройства из приложения Bark на телефоне"
                  }
                  disabled={isDemoActive || barkBusy}
                  autoComplete="off"
                />
                <div className="flex flex-wrap items-center gap-2">
                  <Button
                    type="submit"
                    variant="primary"
                    size="s"
                    disabled={isDemoActive || barkBusy || !barkKeyInput.trim()}
                  >
                    Сохранить
                  </Button>
                  {barkConfigured && (
                    <>
                      <Button
                        type="button"
                        variant="secondary"
                        size="s"
                        disabled={isDemoActive || barkBusy}
                        onClick={() => void sendBarkTest()}
                      >
                        Тест
                      </Button>
                      <Button
                        type="button"
                        variant="secondary"
                        size="s"
                        disabled={isDemoActive || barkBusy}
                        onClick={() => void saveBarkKey("")}
                      >
                        Очистить
                      </Button>
                    </>
                  )}
                </div>
                {barkFeedback && (
                  <div
                    className={`text-xs font-medium ${
                      barkFeedbackError ? "text-[var(--negative)]" : "text-[var(--positive)]"
                    }`}
                    aria-live="polite"
                  >
                    {barkFeedback}
                  </div>
                )}
              </form>
            </Card>

            {/* Browser Credentials Vault */}
            <CredentialsView
              embedded
              demoMode={demoMode}
              isDemoActive={isDemoActive}
              onUnauthorized={onUnauthorized}
            />

            {/* Read-only Messengers List */}
            <MessengersView
              demoMode={demoMode}
              isDemoActive={isDemoActive}
              onUnauthorized={onUnauthorized}
            />
          </div>

          {/* Services Health, Station 2 & System Config */}
          <Card
            label="ТЕЛЕМЕТРИЯ"
            title="Сервисы и Станция 2"
            action={
              <Switch
                label="Demo"
                checked={demoMode}
                onChange={() => onToggleDemo()}
              />
            }
          >
            <div className="space-y-2">
              {services.length === 0 ? (
                <div className="text-xs text-[var(--text-3)]">Нет данных о сервисах…</div>
              ) : (
                services.map((svc) => {
                  const tone =
                    svc.status === "ok"
                      ? "positive"
                      : svc.status === "degraded" || svc.status === "mock"
                        ? "accent"
                        : svc.status === "offline"
                          ? "negative"
                          : "neutral";
                  return (
                    <div
                      key={svc.name}
                      className="flex items-center justify-between gap-3 rounded-[6px] border border-[var(--border-hair)] bg-[var(--surface-panel)] px-3 py-2 text-xs"
                    >
                      <div className="min-w-0">
                        <div className="font-semibold text-[var(--text-1)]">{svc.name}</div>
                        {svc.detail && (
                          <div className="truncate text-[var(--text-3)]">{svc.detail}</div>
                        )}
                      </div>
                      <Badge tone={tone} led>
                        {svc.status}
                      </Badge>
                    </div>
                  );
                })
              )}
            </div>

            <div className="rounded-[6px] border border-[var(--border-hair)] bg-[var(--surface-panel)] p-3 text-xs text-[var(--text-2)]">
              <div className="font-semibold text-[var(--text-1)]">
                Станция 2 (ESPHome Native API)
              </div>
              <div className="mt-1">
                API: {statusSnap?.station?.native_api_status || "—"} ({statusSnap?.station?.mode || "—"})
              </div>
              <div>
                VQE: {statusSnap?.station?.vqe_status || "—"} · Споттер:{" "}
                {statusSnap?.station?.spotter_status || "—"}
              </div>
              <div className="tabular">
                Сущности: {statusSnap?.station?.entity_count ?? "—"} · Heartbeat:{" "}
                {formatClock(statusSnap?.station?.heartbeat_at)} · Uptime:{" "}
                {fmtDuration(statusSnap?.uptime_sec)}
              </div>
            </div>

            <Screen width="100%" padding={10} label="Конфигурация ядра">
              <pre className="max-h-40 overflow-auto font-mono text-[11px] text-[var(--screen-ink)]">
                {statusSnap?.config ? JSON.stringify(statusSnap.config, null, 2) : "—"}
              </pre>
            </Screen>
          </Card>
        </div>
      )}
    </div>
  );
}
