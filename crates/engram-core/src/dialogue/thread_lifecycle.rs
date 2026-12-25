use std::fmt;

use serde::{Deserialize, Serialize};

use crate::config::OpenCodeConfig;
use crate::db::{ThreadRow, TurnPair};
use crate::memory::{redact_secrets, VoiceThreadRecord};

/// Minimum cooldown between consecutive compaction calls on the same voice session.
pub const VOICE_THREAD_COMPACT_COOLDOWN_SEC: i64 = 300;
/// Hard UTF-8 character cap for zero-LLM session rotation handoff prompts.
pub const HANDOFF_MAX_CHARS: usize = 1500;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviousSessionHandoff {
    pub previous_thread_id: String,
    pub closed_at_ms: i64,
    pub close_reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rolling_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_turns: Vec<TurnPair>,
}

fn truncate_handoff_chars(raw: &str, max_chars: usize) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        collapsed
    } else if max_chars <= 1 {
        collapsed.chars().take(max_chars).collect()
    } else {
        let mut out: String = collapsed.chars().take(max_chars - 1).collect();
        out.push('…');
        out
    }
}

impl PreviousSessionHandoff {
    pub fn build(
        thread: &ThreadRow,
        close_reason: &str,
        recent_turns: Vec<TurnPair>,
        closed_at_ms: i64,
    ) -> Option<Self> {
        let summary = thread
            .rolling_summary
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| truncate_handoff_chars(&redact_secrets(s), 700));
        let cleaned_turns: Vec<TurnPair> = recent_turns
            .into_iter()
            .rev()
            .take(2)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .filter_map(|p| {
                let u = truncate_handoff_chars(&redact_secrets(&p.user_content), 160);
                let a = truncate_handoff_chars(&redact_secrets(&p.assistant_content), 180);
                if u.is_empty() && a.is_empty() {
                    None
                } else {
                    Some(TurnPair {
                        user_content: u,
                        assistant_content: a,
                        created_at_ms: p.created_at_ms,
                    })
                }
            })
            .collect();
        if summary.is_none() && cleaned_turns.is_empty() {
            return None;
        }
        Some(Self {
            previous_thread_id: thread.id.clone(),
            closed_at_ms,
            close_reason: redact_secrets(close_reason),
            rolling_summary: summary,
            recent_turns: cleaned_turns,
        })
    }

    pub fn render_prompt_block(&self) -> String {
        let mut out = String::from(
            "Контекст предыдущего диалога (краткая передача после ротации сессии):",
        );
        if let Some(ref s) = self.rolling_summary {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                out.push_str("\nКраткое содержание: ");
                out.push_str(trimmed);
            }
        }
        if !self.recent_turns.is_empty() {
            out.push_str("\nПоследние реплики:");
            for pair in self.recent_turns.iter().rev().take(2).rev() {
                out.push_str("\n- Пользователь: ");
                out.push_str(&pair.user_content);
                out.push_str("\n  ENGRAM: ");
                out.push_str(&pair.assistant_content);
            }
        }
        if out.chars().count() > HANDOFF_MAX_CHARS {
            let mut capped: String = out.chars().take(HANDOFF_MAX_CHARS - 1).collect();
            capped.push('…');
            capped
        } else {
            out
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VoiceThreadPolicy {
    /// Soft token threshold for mid-session compaction (0 = disabled).
    pub compact_tokens: u64,
    /// Soft turn threshold since last compaction (0 = disabled).
    pub compact_turns: u32,
    /// Hard token ceiling that triggers full rotation to a fresh thread (0 = disabled).
    pub rotate_max_tokens: u64,
    /// Hard lifetime turn ceiling that triggers full rotation (0 = disabled).
    pub rotate_max_turns: u32,
    /// Maximum thread age in hours before rotating to a fresh thread (0 = disabled).
    pub rotate_max_age_hours: u64,
    /// Idle duration in seconds since the last user turn before soft idle rotation applies (0 = disabled).
    pub rotate_idle_sec: u64,
    /// Soft effective-token threshold for idle-only rotation (0 = disabled).
    pub rotate_soft_tokens: u64,
    /// Soft dialogue-turn threshold for idle-only rotation (0 = disabled).
    pub rotate_soft_turns: u32,
    /// Idle duration in hours before rotating any thread with >= 1 turn (0 = disabled).
    pub stale_idle_hours: u64,
    /// Cooldown in seconds between consecutive compactions on the same thread.
    pub compact_cooldown_sec: i64,
}

impl Default for VoiceThreadPolicy {
    fn default() -> Self {
        Self {
            compact_tokens: 160_000,
            compact_turns: 40,
            rotate_max_tokens: 320_000,
            rotate_max_turns: 100,
            rotate_max_age_hours: 24,
            rotate_idle_sec: 600,
            rotate_soft_tokens: 60_000,
            rotate_soft_turns: 12,
            stale_idle_hours: 4,
            compact_cooldown_sec: VOICE_THREAD_COMPACT_COOLDOWN_SEC,
        }
    }
}

impl VoiceThreadPolicy {
    pub fn from_opencode_config(cfg: &OpenCodeConfig) -> Self {
        let rotate_idle_sec = if cfg.voice_thread_rotate_idle_sec.is_finite() {
            cfg.voice_thread_rotate_idle_sec.max(0.0).round() as u64
        } else {
            600
        };
        Self {
            compact_tokens: cfg.voice_thread_compact_tokens,
            compact_turns: cfg.voice_thread_compact_turns,
            rotate_max_tokens: cfg.voice_thread_rotate_max_tokens,
            rotate_max_turns: cfg.voice_thread_rotate_max_turns,
            rotate_max_age_hours: cfg.voice_thread_rotate_max_age_hours,
            rotate_idle_sec,
            rotate_soft_tokens: cfg.voice_thread_rotate_soft_tokens,
            rotate_soft_turns: cfg.voice_thread_rotate_soft_turns,
            stale_idle_hours: cfg.voice_thread_stale_idle_hours,
            compact_cooldown_sec: VOICE_THREAD_COMPACT_COOLDOWN_SEC,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VoiceThreadLifecycleState {
    pub created_at_epoch_sec: Option<i64>,
    pub last_user_turn_at_epoch_sec: Option<i64>,
    pub dialogue_turns: u32,
    pub turns_since_compact: u32,
    pub transcript_chars: u64,
    pub last_input_tokens: u64,
    pub compaction_count: u32,
    pub last_compacted_at_epoch_sec: Option<i64>,
}

impl VoiceThreadLifecycleState {
    pub fn effective_tokens(&self) -> u64 {
        self.last_input_tokens.max(self.transcript_chars / 3)
    }

    pub fn has_activity(&self) -> bool {
        self.dialogue_turns > 0
            || self.turns_since_compact > 0
            || self.last_input_tokens > 0
            || self.transcript_chars > 0
    }
}

impl From<&VoiceThreadLifecycleState> for VoiceThreadLifecycleState {
    fn from(value: &VoiceThreadLifecycleState) -> Self {
        value.clone()
    }
}

impl From<&VoiceThreadRecord> for VoiceThreadLifecycleState {
    fn from(rec: &VoiceThreadRecord) -> Self {
        Self {
            created_at_epoch_sec: rec.created_at_epoch_sec,
            last_user_turn_at_epoch_sec: None,
            dialogue_turns: rec.turn_count,
            turns_since_compact: rec.turns_since_compact,
            transcript_chars: 0,
            last_input_tokens: rec.last_input_tokens,
            compaction_count: rec.compaction_count,
            last_compacted_at_epoch_sec: rec.last_compacted_at_epoch_sec,
        }
    }
}

impl From<&ThreadRow> for VoiceThreadLifecycleState {
    fn from(row: &ThreadRow) -> Self {
        Self {
            created_at_epoch_sec: Some(row.created_at_ms / 1000),
            last_user_turn_at_epoch_sec: row.last_user_turn_at_ms.map(|ms| ms / 1000),
            dialogue_turns: row.dialogue_turns,
            turns_since_compact: row.turns_since_compact,
            transcript_chars: row.transcript_chars,
            last_input_tokens: row.last_input_tokens,
            compaction_count: row.compaction_count,
            last_compacted_at_epoch_sec: row.last_compacted_at_ms.map(|ms| ms / 1000),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceThreadMaintenanceReason {
    MaxAgeHours { age_hours: u64, limit_hours: u64 },
    MaxTurns { turns: u32, limit_turns: u32 },
    MaxTokens { tokens: u64, limit_tokens: u64 },
    IdleAccumulated {
        idle_sec: u64,
        turns: u32,
        effective_tokens: u64,
    },
    StaleIdle {
        idle_hours: u64,
        limit_hours: u64,
        turns: u32,
    },
    CompactCooldownEscalated { tokens: u64, limit_tokens: u64 },
    CompactTokens { tokens: u64, limit_tokens: u64 },
    CompactTurns { turns: u32, limit_turns: u32 },
}

pub type VoiceThreadRotateReason = VoiceThreadMaintenanceReason;

impl VoiceThreadMaintenanceReason {
    /// Stable machine-readable prefix stored in `threads.close_reason` and matched by the Web UI.
    pub fn code(&self) -> &'static str {
        match *self {
            Self::MaxAgeHours { .. } => "max_age_hours",
            Self::MaxTurns { .. } => "max_turns",
            Self::MaxTokens { .. } => "max_tokens",
            Self::IdleAccumulated { .. } => "idle_accumulated",
            Self::StaleIdle { .. } => "stale_idle",
            Self::CompactCooldownEscalated { .. } => "compact_cooldown_escalated",
            Self::CompactTokens { .. } => "compact_tokens",
            Self::CompactTurns { .. } => "compact_turns",
        }
    }

    pub fn close_reason(&self) -> String {
        format!("{}: {self}", self.code())
    }
}

impl fmt::Display for VoiceThreadMaintenanceReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::MaxAgeHours {
                age_hours,
                limit_hours,
            } => write!(f, "age {age_hours}h >= {limit_hours}h"),
            Self::MaxTurns { turns, limit_turns } => write!(f, "turns {turns} >= {limit_turns}"),
            Self::MaxTokens {
                tokens,
                limit_tokens,
            } => write!(f, "effective_tokens {tokens} >= {limit_tokens}"),
            Self::IdleAccumulated {
                idle_sec,
                turns,
                effective_tokens,
            } => write!(
                f,
                "idle {idle_sec}s with accumulated context (turns={turns}, effective_tokens={effective_tokens})"
            ),
            Self::StaleIdle {
                idle_hours,
                limit_hours,
                turns,
            } => write!(
                f,
                "stale idle {idle_hours}h >= {limit_hours}h (turns={turns})"
            ),
            Self::CompactCooldownEscalated {
                tokens,
                limit_tokens,
            } => write!(
                f,
                "effective_tokens {tokens} still >= {limit_tokens} right after compaction"
            ),
            Self::CompactTokens {
                tokens,
                limit_tokens,
            } => write!(f, "effective_tokens {tokens} >= {limit_tokens}"),
            Self::CompactTurns { turns, limit_turns } => {
                write!(f, "turns_since_compact {turns} >= {limit_turns}")
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceThreadAction {
    None,
    Compact(VoiceThreadMaintenanceReason),
    Rotate(VoiceThreadMaintenanceReason),
}

/// Evaluates whether the active voice thread should be compacted, rotated, or left alone.
///
/// Rotation checks (hard ceilings and idle closure) always take precedence over compaction.
/// If compaction recently ran (within `compact_cooldown_sec`) and the very next turn still
/// reports effective tokens above `compact_tokens`, we escalate to `Rotate` rather than
/// compacting in a loop.
pub fn evaluate_voice_thread_action<S: Into<VoiceThreadLifecycleState>>(
    meta: S,
    policy: VoiceThreadPolicy,
    now_epoch_sec: i64,
) -> VoiceThreadAction {
    let state: VoiceThreadLifecycleState = meta.into();
    let effective_tokens = state.effective_tokens();
    let idle_sec: Option<u64> = state
        .last_user_turn_at_epoch_sec
        .map(|last| now_epoch_sec.saturating_sub(last).max(0) as u64);

    if policy.rotate_max_age_hours > 0 && state.has_activity() {
        if let Some(created) = state.created_at_epoch_sec {
            let age_sec = now_epoch_sec.saturating_sub(created);
            let limit_sec = (policy.rotate_max_age_hours as i64).saturating_mul(3600);
            if age_sec >= limit_sec {
                return VoiceThreadAction::Rotate(VoiceThreadMaintenanceReason::MaxAgeHours {
                    age_hours: (age_sec / 3600).max(0) as u64,
                    limit_hours: policy.rotate_max_age_hours,
                });
            }
        }
    }

    if policy.rotate_max_turns > 0 && state.dialogue_turns >= policy.rotate_max_turns {
        return VoiceThreadAction::Rotate(VoiceThreadMaintenanceReason::MaxTurns {
            turns: state.dialogue_turns,
            limit_turns: policy.rotate_max_turns,
        });
    }

    if policy.rotate_max_tokens > 0 && effective_tokens >= policy.rotate_max_tokens {
        return VoiceThreadAction::Rotate(VoiceThreadMaintenanceReason::MaxTokens {
            tokens: effective_tokens,
            limit_tokens: policy.rotate_max_tokens,
        });
    }

    if let Some(idle) = idle_sec {
        if policy.stale_idle_hours > 0 && state.dialogue_turns >= 1 {
            let limit_sec = policy.stale_idle_hours.saturating_mul(3600);
            if idle >= limit_sec {
                return VoiceThreadAction::Rotate(VoiceThreadMaintenanceReason::StaleIdle {
                    idle_hours: idle / 3600,
                    limit_hours: policy.stale_idle_hours,
                    turns: state.dialogue_turns,
                });
            }
        }

        if policy.rotate_idle_sec > 0 && idle >= policy.rotate_idle_sec {
            let turns_hit =
                policy.rotate_soft_turns > 0 && state.dialogue_turns >= policy.rotate_soft_turns;
            let tokens_hit =
                policy.rotate_soft_tokens > 0 && effective_tokens >= policy.rotate_soft_tokens;
            if turns_hit || tokens_hit {
                return VoiceThreadAction::Rotate(VoiceThreadMaintenanceReason::IdleAccumulated {
                    idle_sec: idle,
                    turns: state.dialogue_turns,
                    effective_tokens,
                });
            }
        }
    }

    let in_compact_cooldown = state.last_compacted_at_epoch_sec.is_some_and(|last| {
        now_epoch_sec.saturating_sub(last) < policy.compact_cooldown_sec
    });

    if policy.compact_tokens > 0 && effective_tokens >= policy.compact_tokens {
        if state.turns_since_compact == 0 {
            return VoiceThreadAction::None;
        }
        if in_compact_cooldown && state.compaction_count > 0 {
            return VoiceThreadAction::Rotate(
                VoiceThreadMaintenanceReason::CompactCooldownEscalated {
                    tokens: effective_tokens,
                    limit_tokens: policy.compact_tokens,
                },
            );
        }
        return VoiceThreadAction::Compact(VoiceThreadMaintenanceReason::CompactTokens {
            tokens: effective_tokens,
            limit_tokens: policy.compact_tokens,
        });
    }

    if policy.compact_turns > 0 && state.turns_since_compact >= policy.compact_turns {
        if in_compact_cooldown {
            return VoiceThreadAction::None;
        }
        return VoiceThreadAction::Compact(VoiceThreadMaintenanceReason::CompactTurns {
            turns: state.turns_since_compact,
            limit_turns: policy.compact_turns,
        });
    }

    VoiceThreadAction::None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_policy() -> VoiceThreadPolicy {
        VoiceThreadPolicy::default()
    }

    #[test]
    fn fresh_thread_needs_no_action() {
        let now = 1_800_000_000;
        let rec = VoiceThreadRecord::new("thr-1", now - 3600);
        assert_eq!(
            evaluate_voice_thread_action(&rec, default_policy(), now),
            VoiceThreadAction::None
        );
    }

    #[test]
    fn rotates_once_max_age_reached() {
        let now = 1_800_000_000;
        let mut rec = VoiceThreadRecord::new("thr-old", now - 24 * 3600);
        rec.turn_count = 1;
        assert_eq!(
            evaluate_voice_thread_action(&rec, default_policy(), now),
            VoiceThreadAction::Rotate(VoiceThreadMaintenanceReason::MaxAgeHours {
                age_hours: 24,
                limit_hours: 24,
            })
        );
    }

    #[test]
    fn empty_zero_turn_thread_does_not_rotate_at_max_age() {
        let now = 1_800_000_000;
        let rec = VoiceThreadRecord::new("thr-empty", now - 48 * 3600);
        assert_eq!(
            evaluate_voice_thread_action(&rec, default_policy(), now),
            VoiceThreadAction::None
        );

        let empty_state = VoiceThreadLifecycleState {
            created_at_epoch_sec: Some(now - 48 * 3600),
            ..VoiceThreadLifecycleState::default()
        };
        assert_eq!(
            evaluate_voice_thread_action(&empty_state, default_policy(), now),
            VoiceThreadAction::None
        );
    }

    #[test]
    fn maintenance_reason_codes_match_ui_prefixes() {
        let cases = [
            (
                VoiceThreadMaintenanceReason::MaxAgeHours {
                    age_hours: 24,
                    limit_hours: 24,
                },
                "max_age_hours",
            ),
            (
                VoiceThreadMaintenanceReason::MaxTurns {
                    turns: 100,
                    limit_turns: 100,
                },
                "max_turns",
            ),
            (
                VoiceThreadMaintenanceReason::MaxTokens {
                    tokens: 320_000,
                    limit_tokens: 320_000,
                },
                "max_tokens",
            ),
            (
                VoiceThreadMaintenanceReason::IdleAccumulated {
                    idle_sec: 600,
                    turns: 15,
                    effective_tokens: 70_000,
                },
                "idle_accumulated",
            ),
            (
                VoiceThreadMaintenanceReason::StaleIdle {
                    idle_hours: 4,
                    limit_hours: 4,
                    turns: 2,
                },
                "stale_idle",
            ),
            (
                VoiceThreadMaintenanceReason::CompactCooldownEscalated {
                    tokens: 170_000,
                    limit_tokens: 160_000,
                },
                "compact_cooldown_escalated",
            ),
        ];
        for (reason, expected_code) in cases {
            assert_eq!(reason.code(), expected_code);
            let persisted = reason.close_reason();
            assert!(
                persisted.starts_with(&format!("{expected_code}: ")),
                "close_reason {persisted:?} must start with {expected_code:?}"
            );
        }
    }

    #[test]
    fn soft_idle_rotation_triggers_only_after_silence_and_uses_effective_tokens() {
        let now = 1_800_000_000;
        let mut st = VoiceThreadLifecycleState {
            created_at_epoch_sec: Some(now - 3600),
            last_user_turn_at_epoch_sec: Some(now - 120), // active 2m ago (< 600s)
            dialogue_turns: 15,
            turns_since_compact: 15,
            transcript_chars: 210_000, // 70_000 effective tokens
            last_input_tokens: 0,      // pure Realtime WS turn without OpenCode usage
            ..VoiceThreadLifecycleState::default()
        };
        assert_eq!(st.effective_tokens(), 70_000);
        assert_eq!(
            evaluate_voice_thread_action(&st, default_policy(), now),
            VoiceThreadAction::None
        );

        // After 10 min silence: soft idle + accumulation triggers Rotate(IdleAccumulated).
        st.last_user_turn_at_epoch_sec = Some(now - 600);
        assert_eq!(
            evaluate_voice_thread_action(&st, default_policy(), now),
            VoiceThreadAction::Rotate(VoiceThreadRotateReason::IdleAccumulated {
                idle_sec: 600,
                turns: 15,
                effective_tokens: 70_000,
            })
        );

        // Small thread (2 turns, 25k effective tokens) after 10 min stays open.
        st.dialogue_turns = 2;
        st.turns_since_compact = 2;
        st.transcript_chars = 75_000;
        assert_eq!(
            evaluate_voice_thread_action(&st, default_policy(), now),
            VoiceThreadAction::None
        );

        // Same small thread after 4h of silence triggers StaleIdle.
        st.last_user_turn_at_epoch_sec = Some(now - 4 * 3600);
        assert_eq!(
            evaluate_voice_thread_action(&st, default_policy(), now),
            VoiceThreadAction::Rotate(VoiceThreadRotateReason::StaleIdle {
                idle_hours: 4,
                limit_hours: 4,
                turns: 2,
            })
        );

        // Zero-turn thread does not trigger StaleIdle.
        st.dialogue_turns = 0;
        assert_eq!(
            evaluate_voice_thread_action(&st, default_policy(), now),
            VoiceThreadAction::None
        );
    }

    #[test]
    fn compacts_on_token_threshold_and_rotates_on_hard_ceiling() {
        let now = 1_800_000_000;
        let mut rec = VoiceThreadRecord::new("thr-tok", now - 600);
        rec.turn_count = 10;
        rec.turns_since_compact = 10;
        rec.last_input_tokens = 165_000;
        assert_eq!(
            evaluate_voice_thread_action(&rec, default_policy(), now),
            VoiceThreadAction::Compact(VoiceThreadMaintenanceReason::CompactTokens {
                tokens: 165_000,
                limit_tokens: 160_000,
            })
        );

        rec.last_input_tokens = 325_000;
        assert_eq!(
            evaluate_voice_thread_action(&rec, default_policy(), now),
            VoiceThreadAction::Rotate(VoiceThreadMaintenanceReason::MaxTokens {
                tokens: 325_000,
                limit_tokens: 320_000,
            })
        );
    }

    #[test]
    fn compacts_on_turns_and_rotates_on_max_turns() {
        let now = 1_800_000_000;
        let mut rec = VoiceThreadRecord::new("thr-turns", now - 600);
        rec.turn_count = 40;
        rec.turns_since_compact = 40;
        assert_eq!(
            evaluate_voice_thread_action(&rec, default_policy(), now),
            VoiceThreadAction::Compact(VoiceThreadMaintenanceReason::CompactTurns {
                turns: 40,
                limit_turns: 40,
            })
        );

        rec.turn_count = 100;
        rec.turns_since_compact = 5;
        assert_eq!(
            evaluate_voice_thread_action(&rec, default_policy(), now),
            VoiceThreadAction::Rotate(VoiceThreadMaintenanceReason::MaxTurns {
                turns: 100,
                limit_turns: 100,
            })
        );
    }

    #[test]
    fn prevents_compact_loop_and_escalates_if_tokens_stay_high_after_compact() {
        let now = 1_800_000_000;
        let mut rec = VoiceThreadRecord::new("thr-loop", now - 1200);
        rec.turn_count = 10;
        rec.turns_since_compact = 0;
        rec.compaction_count = 1;
        rec.last_compacted_at_epoch_sec = Some(now - 30);
        rec.last_input_tokens = 170_000;
        assert_eq!(
            evaluate_voice_thread_action(&rec, default_policy(), now),
            VoiceThreadAction::None
        );

        rec.turns_since_compact = 1;
        assert_eq!(
            evaluate_voice_thread_action(&rec, default_policy(), now),
            VoiceThreadAction::Rotate(VoiceThreadMaintenanceReason::CompactCooldownEscalated {
                tokens: 170_000,
                limit_tokens: 160_000,
            })
        );
    }

    #[test]
    fn zero_thresholds_disable_all_triggers() {
        let now = 1_800_000_000;
        let st = VoiceThreadLifecycleState {
            created_at_epoch_sec: Some(now - 10 * 24 * 3600),
            last_user_turn_at_epoch_sec: Some(now - 24 * 3600),
            dialogue_turns: 500,
            turns_since_compact: 500,
            transcript_chars: 3_000_000,
            last_input_tokens: 999_999,
            compaction_count: 2,
            last_compacted_at_epoch_sec: Some(now - 10),
        };
        let disabled = VoiceThreadPolicy {
            compact_tokens: 0,
            compact_turns: 0,
            rotate_max_tokens: 0,
            rotate_max_turns: 0,
            rotate_max_age_hours: 0,
            rotate_idle_sec: 0,
            rotate_soft_tokens: 0,
            rotate_soft_turns: 0,
            stale_idle_hours: 0,
            compact_cooldown_sec: 300,
        };
        assert_eq!(
            evaluate_voice_thread_action(&st, disabled, now),
            VoiceThreadAction::None
        );
    }

    #[test]
    fn previous_session_handoff_redacts_and_caps_at_1500_chars() {
        let thr = ThreadRow {
            id: "thr_old".to_string(),
            opencode_session_id: Some("ses-1".to_string()),
            title: Some("Тема".to_string()),
            status: "active".to_string(),
            close_reason: None,
            episode_id: "episode:thread:thr_old".to_string(),
            created_at_ms: 1000,
            last_user_turn_at_ms: Some(2000),
            closed_at_ms: None,
            dialogue_turns: 12,
            turns_since_compact: 12,
            compaction_count: 0,
            last_compacted_at_ms: None,
            transcript_chars: 10_000,
            last_input_tokens: 70_000,
            rolling_summary: Some(format!(
                "Обсуждали ключ Bearer supersecrettoken12345 {}",
                "Д".repeat(1200)
            )),
            handoff_json: None,
        };
        let pairs = vec![
            TurnPair {
                user_content: format!("Вопрос 1 {}", "А".repeat(400)),
                assistant_content: format!("Ответ 1 {}", "Б".repeat(400)),
                created_at_ms: 1500,
            },
            TurnPair {
                user_content: "Последний вопрос".to_string(),
                assistant_content: "Последний ответ".to_string(),
                created_at_ms: 2000,
            },
        ];
        let handoff =
            PreviousSessionHandoff::build(&thr, "idle_accumulated", pairs, 3000).unwrap();
        let block = handoff.render_prompt_block();
        assert!(block.chars().count() <= HANDOFF_MAX_CHARS);
        assert!(!block.contains("supersecrettoken12345"));
        assert!(block.contains("Bearer [REDACTED]"));
        assert!(block.contains("Последний ответ"));
    }
}
