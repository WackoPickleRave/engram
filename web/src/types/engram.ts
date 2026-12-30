export type VoicePipelineMode = "local" | "realtime";

export type VoiceState =
  | "idle"
  | "listening"
  | "thinking"
  | "speaking"
  | "red_muted"
  | "offline";

export type NavTabId =
  | "console"
  | "tasks"
  | "calendar"
  | "memory"
  | "skills"
  | "system";

export interface LedPanel {
  source: "live" | "mock" | "demo" | "offline" | string;
  synced?: boolean;
  seq?: number;
  updated_at?: string;
  voice_state?: VoiceState | string;
  mic_muted?: boolean;
  illuminance_lx?: number;
  on: boolean;
  voice_indication: boolean;
  brightness: number;
  led_speed: number;
  led_speed_min?: number;
  led_speed_max?: number;
  led_speed_step?: number;
  rgb: [number, number, number];
  effect: string;
  available_effects: string[];
  music_visualization: string;
  available_music_visualizations: string[];
  engine_available?: boolean;
  engine_error?: string | null;
}

export type LedEffectVarValue = string | string[] | number | boolean;
export type LedEffectVars = Record<string, LedEffectVarValue>;

export type LedEffectSchemaControl =
  | {
      type: "color";
      label?: string;
      default: string;
    }
  | {
      type: "palette";
      label?: string;
      default: string[];
      min_stops?: number;
      max_stops?: number;
    }
  | {
      type: "number";
      label?: string;
      min: number;
      max: number;
      step: number;
      default: number;
    }
  | {
      type: "boolean";
      label?: string;
      default: boolean;
    };

export interface LedEffectMeta {
  name: string;
  description: string;
}

export interface LedEngineRuntime {
  version: number;
  on: boolean;
  effect: string;
  rgb: [number, number, number];
  led_speed: number;
  last_error?: string | null;
}

export interface LedEffectCatalogEntry {
  id: string;
  builtin: boolean;
  meta: LedEffectMeta;
  schema: Record<string, LedEffectSchemaControl>;
  vars: LedEffectVars;
  has_override: boolean;
  source?: string;
}

export interface LedCatalogResponse {
  ok: boolean;
  engine_available: boolean;
  runtime: LedEngineRuntime | null;
  last_error?: string | null;
  available_effects: string[];
  effects: LedEffectCatalogEntry[];
  led_panel?: LedPanel;
  error?: string;
}

export interface LedEffectVarsResponse {
  ok: boolean;
  id: string;
  vars: LedEffectVars;
  has_override: boolean;
  error?: string;
}

export interface LedEffectSaveResponse {
  ok: boolean;
  effect?: LedEffectCatalogEntry;
  led_panel?: LedPanel;
  error?: string;
}

export interface LedEffectDeleteResponse {
  ok: boolean;
  deleted?: string;
  runtime?: LedEngineRuntime;
  led_panel?: LedPanel;
  error?: string;
}

export type LedPanelPatch = Partial<LedPanel> & {
  vars?: LedEffectVars;
};

export interface ThinkingStep {
  id?: string;
  kind?: string;
  status: "running" | "completed" | "failed" | "interrupted" | "waiting_approval" | string;
  label: string;
  detail?: string;
  args_json?: string | null;
  result_preview?: string | null;
  command?: string | null;
  exit_code?: number | null;
  error?: string | null;
  duration_ms?: number;
  started_at?: string | number;
  finished_at?: string | number;
}

export interface ActiveTurn {
  turn_id?: string;
  phase?: "thinking" | "calling_tool" | "waiting_approval" | "responding" | string;
  steps?: ThinkingStep[];
  reasoning_text?: string;
  partial_reply?: string;
}

export interface ChoiceOption {
  label: string;
  description?: string;
}

export interface TranscriptChoices {
  question?: string;
  options: ChoiceOption[];
  allow_custom?: boolean;
}

export interface UserInputQuestion {
  id: string;
  header?: string;
  question: string;
  options: ChoiceOption[];
  allow_custom?: boolean;
  is_secret?: boolean;
}

export interface UserInputRequest {
  request_id: string;
  thread_id?: string;
  turn_id?: string;
  questions: UserInputQuestion[];
  status: "pending" | "answered" | "expired" | "cancelled" | string;
  answers?: Record<string, string[]>;
  created_at?: string;
  expires_at?: string;
  resolved_at?: string;
}

export interface TranscriptEntry {
  id: string;
  seq?: number;
  role?: "user" | "assistant" | "system" | string;
  kind?: "task_event" | "t3_watch" | "system_notice" | "thread_divider" | string;
  channel?: string | null;
  text: string;
  timestamp?: string;
  latency_ms?: number;
  turn_id?: string;
  interrupted?: boolean;
  reasoning_summary?: string;
  thinking?: ThinkingStep[];
  task_ref?: {
    task_id: string;
    status: string;
    title?: string;
  };
  choices?: TranscriptChoices;
}

export interface Approval {
  approval_id?: string;
  id?: string;
  status: "pending" | "approved" | "denied" | "expired" | string;
  title?: string;
  summary?: string;
  tool_name?: string;
  command?: string;
  reason?: string;
  task_id?: string;
  expires_at?: string;
  created_at?: string;
  resolved_by?: string;
}

export interface BackgroundTask {
  task_id: string;
  title: string;
  status: "running" | "waiting_approval" | "completed" | "failed" | "cancelled" | string;
  kind?: "background" | "assistant_work" | string;
  created_at?: string;
  updated_at?: string;
  progress?: string;
  summary?: string;
  current_step?: string;
  reasoning_preview?: string;
  steps?: ThinkingStep[];
  output_tail?: string;
  approval_id?: string;
  elapsed_sec?: number | null;
  error?: string;
}

export interface TasksListResponse {
  ok: boolean;
  tasks: BackgroundTask[];
  total?: number;
  limit?: number;
  offset?: number;
  has_more?: boolean;
  error?: string;
}

export interface T3Watch {
  watch_id: string;
  thread_id: string;
  subject: string;
  status: "waiting" | "replied" | "expired" | "failed" | string;
  created_at?: string;
  updated_at?: string;
  reply_preview?: string;
}

export type CalendarEventKind = "event" | "ai_task";

export interface CalendarEvent {
  id: string;
  title: string;
  description: string;
  start_at: string;
  end_at: string | null;
  all_day: boolean;
  rrule: string | null;
  location: string | null;
  color: string | null;
  created_by: "user" | "ai" | string;
  created_at: string;
  updated_at: string;
  kind?: CalendarEventKind;
  task_prompt?: string | null;
  enabled?: boolean;
  last_run_at?: string | null;
  last_task_id?: string | null;
  last_run_status?: string | null;
  next_run_at?: string | null;
}

export interface CalendarEventInput {
  title: string;
  description?: string;
  start_at: string;
  end_at?: string | null;
  all_day?: boolean;
  rrule?: string | null;
  location?: string | null;
  color?: string | null;
  created_by?: "user" | "ai";
  kind?: CalendarEventKind;
  task_prompt?: string | null;
  enabled?: boolean;
}

export interface CalendarEventsResponse {
  ok: boolean;
  events: CalendarEvent[];
  error?: string;
}

export interface CalendarEventResponse {
  ok: boolean;
  event?: CalendarEvent;
  error?: string;
}

export interface CalendarRunResponse {
  ok: boolean;
  task_id?: string | null;
  status?: string;
  event?: CalendarEvent;
  error?: string;
  message?: string;
}

export interface CalendarSubscriptionResponse {
  ok: boolean;
  ics_token: string;
  feed_path: string;
  export_path: string;
  error?: string;
}

export interface MediaState {
  playback_state?: "playing" | "paused" | "idle" | "stopped" | string;
  artist?: string;
  track_title?: string;
  browser_streaming?: boolean;
  browser_active_url?: string;
  volume?: number;
  source?: string;
  ducking_active?: boolean;
  music_assistant_connected?: boolean;
  music_assistant_status?: string;
  browser_bridge_connected?: boolean;
  playback_mode?: "link" | "browser" | string;
  browser_music_service?: string;
}

export interface ServiceHealth {
  name: string;
  status: "ok" | "degraded" | "offline" | "mock" | "unknown" | string;
  detail?: string;
}

export interface StatusSnapshot {
  demo_mode?: boolean;
  admin_auth_required?: boolean;
  uptime_sec?: number;
  config?: Record<string, unknown>;
  station?: {
    connected?: boolean;
    mode?: string;
    native_api_status?: string;
    vqe_status?: string;
    spotter_status?: string;
    entity_count?: number;
    heartbeat_at?: string;
    led_state?: VoiceState | string;
    led_panel?: LedPanel;
  };
  dialogue?: {
    mode?: "continuous" | "question_only" | "off" | string;
    fsm_state?: string;
    fsm_duration_sec?: number;
    turn_count?: number;
    follow_up_window_sec?: number;
    last_close_reason?: string | null;
    voice_thread_id?: string | null;
    thread_turns?: number;
    thread_effective_tokens?: number;
    thread_idle_sec?: number | null;
    pending_memory_turns?: number;
    consolidating?: boolean;
    last_consolidated_at_ms?: number | null;
    active_turn?: ActiveTurn | null;
    transcript?: TranscriptEntry[];
    latencies?: {
      stt_ms?: number | null;
      llm_first_token_ms?: number | null;
      delegation_ms?: number | null;
      tts_first_audio_ms?: number | null;
      tts_chunk_ms?: number | null;
      total_ms?: number | null;
      updated_at?: string | null;
    };
  };
  voice?: {
    pipeline_mode?: VoicePipelineMode | string;
    realtime_configured?: boolean;
    realtime_status?: string;
    realtime_voice?: string;
    realtime_output_gain?: number;
    realtime_last_fallback_reason?: string | null;
    vad_backend?: string;
    stt_engine?: string;
    tts_engine?: string;
  };
  media?: MediaState;
  opencode?: {
    connected?: boolean;
    authenticated?: boolean;
    opencode_api_key_set?: boolean;
    alibaba_api_key_set?: boolean;
    workspace_id?: string;
    status?: string;
    account?: string | null;
    provider?: string;
    working_model?: string;
    realtime_model?: string;
    reasoning_effort?: string;
    tool_choice?: string;
    tasks?: BackgroundTask[];
  };
  tasks?: BackgroundTask[];
  approvals?: Approval[];
  user_inputs?: UserInputRequest[];
  t3_watches?: T3Watch[];
  services?: ServiceHealth[];
}

export interface DialogueSettings {
  mode: "continuous" | "question_only" | "off";
  follow_up_min_sec: number;
  follow_up_base_sec: number;
  follow_up_ask_bonus_sec: number;
  follow_up_max_sec: number;
  follow_up_vad_threshold: number;
  follow_up_vad_min_speech_ms: number;
  closing_ack_mode: "brief" | "silent";
  approval_timeout_sec: number;
  notify_idle_silence_sec: number;
  notify_coalesce_window_sec: number;
}

export interface OpenCodeSettings {
  tool_progress_feedback_sec: number;
}

export interface VoiceLocalVadSettings {
  threshold: number;
  min_speech_ms: number;
  silence_end_ms: number;
  no_speech_timeout_sec: number;
  max_utterance_sec: number;
}

export interface VoiceLocalSttSettings {
  engine: "gigaam_onnx" | "faster_whisper";
  model: string;
  quantization: "int8" | "none";
}

export type TtsNormalizationMode = "none" | "tts" | "chat_and_tts";

export interface TtsChunkerSettings {
  min_first_chars: number;
  min_first_words: number;
  min_next_chars: number;
  clause_split_chars: number;
  short_message_max_chars: number;
}

export interface TtsSilenceTrimSettings {
  threshold: number;
  lead_pad_ms: number;
  trail_pad_ms: number;
  fade_ms: number;
}

export interface VoiceLocalTtsSettings {
  engine: "supertonic" | "silero" | "piper";
  voice: "M1" | "M2" | "M3" | "M4" | "M5" | "F1" | "F2" | "F3" | "F4" | "F5";
  speaker: string;
  speed: number;
  steps: number;
  sample_rate: 16000 | 22050 | 24000 | 44100;
  normalization: TtsNormalizationMode;
  chunker: TtsChunkerSettings;
  silence_trim: TtsSilenceTrimSettings;
}

export interface VoiceLocalSettings {
  vad: VoiceLocalVadSettings;
  stt: VoiceLocalSttSettings;
  tts: VoiceLocalTtsSettings;
}

export interface RoomCorrectionBand {
  freq_hz: number;
  gain_db: number;
}

export interface RoomCorrectionState {
  available: boolean;
  calibrated: boolean;
  enabled: boolean;
  calibrating: boolean;
  calibrated_at?: string | null;
  preamp_db?: number | null;
  bands?: RoomCorrectionBand[];
  loudness_leveling?: number;
  last_error?: string | null;
}

export interface BrowserEngine {
  id: string;
  name: string;
  installed: boolean;
}

export interface BrowserStatus {
  active_engine?: string;
  available_engines?: BrowserEngine[];
  cdp_ready?: boolean;
  vnc_ready?: boolean;
  switching?: boolean;
  current_url?: string;
  error?: string;
}

export interface CastStreamSettings {
  resolution: "1080p" | "720p";
  fps: 24 | 30 | 60;
  latency_preset: "ultra_low" | "balanced" | "compatible";
  transport: "auto" | "fmp4" | "hls";
  audio_output: "station" | "cast";
}

/** Browser credentials vault entry. The password is write-only and never returned. */
export interface BrowserCredential {
  id: string;
  domain: string;
  login: string;
  note: string | null;
  updated_at: string | null;
}

export interface MessengerEntry {
  id: string;
  name: string;
  url: string;
  note: string;
  updated_at: string;
}

export interface BrowserCredentialMatch {
  ok: boolean;
  host?: string;
  matched_domain?: string | null;
  entries?: BrowserCredential[];
  error?: string;
}

export interface CastDevice {
  id?: string;
  name: string;
  host: string;
  port?: number;
  aliases?: string[];
  uuid?: string;
  model?: string;
  is_default?: boolean;
}

export interface CastState {
  stream_settings?: Partial<CastStreamSettings>;
  devices?: CastDevice[];
  session?: {
    active?: boolean;
    device?: CastDevice | string;
    last_error?: string | null;
  };
  bridge_cast?: {
    active?: boolean;
    ffmpeg_running?: boolean;
    last_error?: string | null;
  };
}

export interface SkillSummary {
  slug: string;
  name?: string;
  description?: string;
  path: string;
  frontmatter_valid?: boolean;
}

export interface SkillLink {
  label?: string;
  slug?: string;
  target_path: string;
  exists: boolean;
}

export interface SkillFileResponse {
  path: string;
  content: string;
  is_main: boolean;
  frontmatter_warnings?: string[];
  links?: SkillLink[];
}

export interface MemoryGraphData {
  ok?: boolean;
  nodes?: Array<Record<string, unknown>>;
  links?: Array<Record<string, unknown>>;
  edges?: Array<Record<string, unknown>>;
  stats?: {
    topics?: number;
    episodes?: number;
    facts?: number;
    links?: number;
    notes?: number;
  };
  error?: string;
}

export type LogLevelFilter = "all" | "info" | "warn" | "error";

export interface LogEntry {
  seq: number;
  timestamp: string;
  level: string;
  target: string;
  source: string;
  message: string;
}

export interface LogSnapshotPayload {
  source: string;
  available_sources?: string[];
  log_level?: string;
  capacity?: number;
  total_buffered?: number;
  latest_seq?: number;
  entries: LogEntry[];
}

export interface ThreadSummary {
  id: string;
  title?: string | null;
  status: "active" | "closed" | string;
  close_reason?: string | null;
  episode_id: string;
  created_at_ms: number;
  last_user_turn_at_ms?: number | null;
  closed_at_ms?: number | null;
  dialogue_turns: number;
  turns_since_compact: number;
  compaction_count: number;
  last_compacted_at_ms?: number | null;
  transcript_chars: number;
  last_input_tokens: number;
  effective_tokens: number;
  rolling_summary?: string | null;
}

export interface ThreadsListResponse {
  ok: boolean;
  active_thread_id?: string | null;
  has_more: boolean;
  threads: ThreadSummary[];
  error?: string;
}

export interface ToolCallRecord {
  id: number;
  thread_id: string;
  turn_id?: string | null;
  message_seq?: number | null;
  call_id?: string | null;
  kind?: string | null;
  name: string;
  args_json?: string | null;
  result_preview?: string | null;
  status: string;
  started_at_ms: number;
  finished_at_ms?: number | null;
  duration_ms?: number | null;
}

export interface ThreadMessageRecord {
  seq: number;
  id: string;
  thread_id: string;
  turn_id?: string | null;
  role: string;
  kind?: string | null;
  channel?: string | null;
  content: string;
  reasoning_summary?: string | null;
  choices_json?: string | null;
  task_ref_json?: string | null;
  interrupted: boolean;
  latency_json?: string | null;
  created_at_ms: number;
  tool_calls: ToolCallRecord[];
}

export interface ThreadMessagesResponse {
  ok: boolean;
  thread: ThreadSummary;
  messages: ThreadMessageRecord[];
  has_more: boolean;
  next_before_seq?: number | null;
  error?: string;
}

export interface ThreadSearchHit {
  seq: number;
  message_id: string;
  thread_id: string;
  thread_title?: string | null;
  thread_status: string;
  role: string;
  channel?: string | null;
  content: string;
  snippet: string;
  created_at_ms: number;
}

export interface ThreadSearchResponse {
  ok: boolean;
  query: string;
  results: ThreadSearchHit[];
  error?: string;
}

export interface DialogueResetResponse {
  ok: boolean;
  thread_id?: string;
  episode_id?: string;
  created_at_ms?: number;
  error?: string;
}

export interface MemoryConsolidateSummary {
  skipped: boolean;
  episode_id?: string | null;
  topics_upserted: number;
  facts_upserted: number;
  edges_created: number;
}

export interface MemoryConsolidateResponse {
  ok: boolean;
  summary?: MemoryConsolidateSummary;
  error?: string;
}
