use std::fmt;

use crate::config::CodexConfig;
use crate::memory::VoiceThreadRecord;

/// Minimum cooldown between consecutive `thread/compact/start` calls on the same thread.
pub const VOICE_THREAD_COMPACT_COOLDOWN_SEC: i64 = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VoiceThreadPolicy {
    /// Soft token threshold for `thread/compact/start` (0 = disabled).
    pub compact_tokens: u64,
    /// Soft turn threshold since last compaction for `thread/compact/start` (0 = disabled).
    pub compact_turns: u32,
    /// Hard token ceiling that triggers full rotation to a fresh thread (0 = disabled).
    pub rotate_max_tokens: u64,
    /// Hard lifetime turn ceiling that triggers full rotation (0 = disabled).
    pub rotate_max_turns: u32,
    /// Maximum thread age in hours before rotating to a fresh thread (0 = disabled).
    pub rotate_max_age_hours: u64,
    /// Cooldown in seconds between consecutive compactions on the same thread.
    pub compact_cooldown_sec: i64,
}

impl VoiceThreadPolicy {
    pub fn from_codex_config(cfg: &CodexConfig) -> Self {
        Self {
            compact_tokens: cfg.voice_thread_compact_tokens,
            compact_turns: cfg.voice_thread_compact_turns,
            rotate_max_tokens: cfg.voice_thread_rotate_max_tokens,
            rotate_max_turns: cfg.voice_thread_rotate_max_turns,
            rotate_max_age_hours: cfg.voice_thread_rotate_max_age_hours,
            compact_cooldown_sec: VOICE_THREAD_COMPACT_COOLDOWN_SEC,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceThreadMaintenanceReason {
    MaxAgeHours { age_hours: u64, limit_hours: u64 },
    MaxTurns { turns: u32, limit_turns: u32 },
    MaxTokens { tokens: u64, limit_tokens: u64 },
    CompactCooldownEscalated { tokens: u64, limit_tokens: u64 },
    CompactTokens { tokens: u64, limit_tokens: u64 },
    CompactTurns { turns: u32, limit_turns: u32 },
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
            } => write!(f, "last_input_tokens {tokens} >= {limit_tokens}"),
            Self::CompactCooldownEscalated {
                tokens,
                limit_tokens,
            } => write!(
                f,
                "last_input_tokens {tokens} still >= {limit_tokens} right after compaction"
            ),
            Self::CompactTokens {
                tokens,
                limit_tokens,
            } => write!(f, "last_input_tokens {tokens} >= {limit_tokens}"),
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
/// Rotation checks always take precedence over compaction. If compaction recently ran
/// (within `compact_cooldown_sec`) and the very next turn still reports tokens above
/// `compact_tokens`, we escalate to `Rotate` rather than compacting in a loop.
pub fn evaluate_voice_thread_action(
    meta: &VoiceThreadRecord,
    policy: VoiceThreadPolicy,
    now_epoch_sec: i64,
) -> VoiceThreadAction {
    if policy.rotate_max_age_hours > 0 {
        if let Some(created) = meta.created_at_epoch_sec {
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

    if policy.rotate_max_turns > 0 && meta.turn_count >= policy.rotate_max_turns {
        return VoiceThreadAction::Rotate(VoiceThreadMaintenanceReason::MaxTurns {
            turns: meta.turn_count,
            limit_turns: policy.rotate_max_turns,
        });
    }

    if policy.rotate_max_tokens > 0 && meta.last_input_tokens >= policy.rotate_max_tokens {
        return VoiceThreadAction::Rotate(VoiceThreadMaintenanceReason::MaxTokens {
            tokens: meta.last_input_tokens,
            limit_tokens: policy.rotate_max_tokens,
        });
    }

    let in_compact_cooldown = meta.last_compacted_at_epoch_sec.is_some_and(|last| {
        now_epoch_sec.saturating_sub(last) < policy.compact_cooldown_sec
    });

    if policy.compact_tokens > 0 && meta.last_input_tokens >= policy.compact_tokens {
        if meta.turns_since_compact == 0 {
            return VoiceThreadAction::None;
        }
        if in_compact_cooldown && meta.compaction_count > 0 {
            return VoiceThreadAction::Rotate(
                VoiceThreadMaintenanceReason::CompactCooldownEscalated {
                    tokens: meta.last_input_tokens,
                    limit_tokens: policy.compact_tokens,
                },
            );
        }
        return VoiceThreadAction::Compact(VoiceThreadMaintenanceReason::CompactTokens {
            tokens: meta.last_input_tokens,
            limit_tokens: policy.compact_tokens,
        });
    }

    if policy.compact_turns > 0 && meta.turns_since_compact >= policy.compact_turns {
        if in_compact_cooldown {
            return VoiceThreadAction::None;
        }
        return VoiceThreadAction::Compact(VoiceThreadMaintenanceReason::CompactTurns {
            turns: meta.turns_since_compact,
            limit_turns: policy.compact_turns,
        });
    }

    VoiceThreadAction::None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_policy() -> VoiceThreadPolicy {
        VoiceThreadPolicy {
            compact_tokens: 60_000,
            compact_turns: 20,
            rotate_max_tokens: 120_000,
            rotate_max_turns: 60,
            rotate_max_age_hours: 24,
            compact_cooldown_sec: 300,
        }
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
        let rec = VoiceThreadRecord::new("thr-old", now - 24 * 3600);
        assert_eq!(
            evaluate_voice_thread_action(&rec, default_policy(), now),
            VoiceThreadAction::Rotate(VoiceThreadMaintenanceReason::MaxAgeHours {
                age_hours: 24,
                limit_hours: 24,
            })
        );
    }

    #[test]
    fn compacts_on_token_threshold_and_rotates_on_hard_ceiling() {
        let now = 1_800_000_000;
        let mut rec = VoiceThreadRecord::new("thr-tok", now - 600);
        rec.turn_count = 5;
        rec.turns_since_compact = 5;
        rec.last_input_tokens = 65_000;
        assert_eq!(
            evaluate_voice_thread_action(&rec, default_policy(), now),
            VoiceThreadAction::Compact(VoiceThreadMaintenanceReason::CompactTokens {
                tokens: 65_000,
                limit_tokens: 60_000,
            })
        );

        rec.last_input_tokens = 125_000;
        assert_eq!(
            evaluate_voice_thread_action(&rec, default_policy(), now),
            VoiceThreadAction::Rotate(VoiceThreadMaintenanceReason::MaxTokens {
                tokens: 125_000,
                limit_tokens: 120_000,
            })
        );
    }

    #[test]
    fn compacts_on_turns_and_rotates_on_max_turns() {
        let now = 1_800_000_000;
        let mut rec = VoiceThreadRecord::new("thr-turns", now - 600);
        rec.turn_count = 20;
        rec.turns_since_compact = 20;
        assert_eq!(
            evaluate_voice_thread_action(&rec, default_policy(), now),
            VoiceThreadAction::Compact(VoiceThreadMaintenanceReason::CompactTurns {
                turns: 20,
                limit_turns: 20,
            })
        );

        rec.turn_count = 60;
        rec.turns_since_compact = 5;
        assert_eq!(
            evaluate_voice_thread_action(&rec, default_policy(), now),
            VoiceThreadAction::Rotate(VoiceThreadMaintenanceReason::MaxTurns {
                turns: 60,
                limit_turns: 60,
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
        rec.last_input_tokens = 70_000;
        // Immediately after compaction (no new turn yet), do nothing.
        assert_eq!(
            evaluate_voice_thread_action(&rec, default_policy(), now),
            VoiceThreadAction::None
        );

        // Next turn arrives during cooldown and tokens are STILL >= compact_tokens -> escalate to Rotate.
        rec.turns_since_compact = 1;
        assert_eq!(
            evaluate_voice_thread_action(&rec, default_policy(), now),
            VoiceThreadAction::Rotate(VoiceThreadMaintenanceReason::CompactCooldownEscalated {
                tokens: 70_000,
                limit_tokens: 60_000,
            })
        );
    }

    #[test]
    fn zero_thresholds_disable_all_triggers() {
        let now = 1_800_000_000;
        let mut rec = VoiceThreadRecord::new("thr-off", now - 10 * 24 * 3600);
        rec.turn_count = 500;
        rec.turns_since_compact = 500;
        rec.last_input_tokens = 999_999;
        let disabled = VoiceThreadPolicy {
            compact_tokens: 0,
            compact_turns: 0,
            rotate_max_tokens: 0,
            rotate_max_turns: 0,
            rotate_max_age_hours: 0,
            compact_cooldown_sec: 300,
        };
        assert_eq!(
            evaluate_voice_thread_action(&rec, disabled, now),
            VoiceThreadAction::None
        );
    }
}
