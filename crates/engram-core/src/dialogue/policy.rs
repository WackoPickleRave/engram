use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DialogueMode {
    #[default]
    Continuous,
    QuestionOnly,
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClosingAckMode {
    #[default]
    Brief,
    Silent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LlmDirective {
    Ask,
    Continue,
    End,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserDialogueAct {
    QuestionOrFollowUp,
    #[default]
    ConversationalOrConfirmation,
    ClosingSoft,
    ClosingExplicit,
    NoiseOrFiller,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantDialogueAct {
    DirectQuestion,
    OpenOffer,
    #[default]
    InformativeAnswer,
    TaskAcknowledgment,
    Farewell,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloseReason {
    ExplicitClosing,
    SoftClosing,
    LlmEnded,
    SilenceTimeout,
    NoiseRejected,
    LocalCommandOneShot,
    ModeOff,
    BargeInReset,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DialogueSessionState {
    pub session_id: String,
    pub turn_count: u32,
    pub last_assistant_act: Option<AssistantDialogueAct>,
    pub last_user_act: Option<UserDialogueAct>,
    pub consecutive_rejected: u32,
    pub last_score: f32,
    pub last_window_sec: f32,
    pub last_close_reason: Option<CloseReason>,
}

impl Default for DialogueSessionState {
    fn default() -> Self {
        Self {
            session_id: String::new(),
            turn_count: 0,
            last_assistant_act: None,
            last_user_act: None,
            consecutive_rejected: 0,
            last_score: 0.0,
            last_window_sec: 4.0,
            last_close_reason: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UserUtteranceClassification {
    pub act: UserDialogueAct,
    pub is_noise_or_filler: bool,
    pub is_closing: bool,
    pub is_immediate_stop: bool,
    pub is_polite_closing: bool,
    pub closing_ack_phrase: Option<String>,
}

impl Default for UserUtteranceClassification {
    fn default() -> Self {
        Self {
            act: UserDialogueAct::ConversationalOrConfirmation,
            is_noise_or_filler: false,
            is_closing: false,
            is_immediate_stop: false,
            is_polite_closing: false,
            closing_ack_phrase: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ContinuationDecision {
    pub should_continue: bool,
    pub score: f32,
    pub follow_up_window_sec: f32,
    pub close_reason: Option<CloseReason>,
}

impl Default for ContinuationDecision {
    fn default() -> Self {
        Self {
            should_continue: false,
            score: 0.0,
            follow_up_window_sec: 4.0,
            close_reason: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DialogueContinuationPolicy {
    pub mode: DialogueMode,
    pub closing_ack_mode: ClosingAckMode,
    pub follow_up_min_sec: f32,
    pub follow_up_base_sec: f32,
    pub follow_up_ask_bonus_sec: f32,
    pub follow_up_max_sec: f32,
    pub follow_up_momentum_bonus_sec: f32,
    pub follow_up_confidence_bonus_sec: f32,
    pub follow_up_vad_threshold: f32,
    pub follow_up_vad_min_speech_ms: u32,
    pub w0: f32,
    pub w_llm: f32,
    pub w_asst: f32,
    pub w_user: f32,
    pub w_mom: f32,
    pub w_pen: f32,
    pub tau_cont: f32,
}

impl Default for DialogueContinuationPolicy {
    fn default() -> Self {
        Self {
            mode: DialogueMode::Continuous,
            closing_ack_mode: ClosingAckMode::Brief,
            follow_up_min_sec: 3.0,
            follow_up_base_sec: 4.0,
            follow_up_ask_bonus_sec: 3.0,
            follow_up_max_sec: 8.0,
            follow_up_momentum_bonus_sec: 0.4,
            follow_up_confidence_bonus_sec: 0.2,
            follow_up_vad_threshold: 0.55,
            follow_up_vad_min_speech_ms: 220,
            w0: 0.20,
            w_llm: 2.2,
            w_asst: 1.6,
            w_user: 1.4,
            w_mom: 0.8,
            w_pen: 1.5,
            tau_cont: 0.50,
        }
    }
}

impl DialogueContinuationPolicy {
    pub fn momentum(turn_count: u32) -> f32 {
        if turn_count <= 1 {
            return 0.0;
        }
        1.0 - (-0.5_f32 * ((turn_count - 1) as f32)).exp()
    }

    pub fn noise_penalty(consecutive_rejected: u32) -> f32 {
        (0.5_f32 * (consecutive_rejected as f32)).min(1.0)
    }

    pub fn compute_follow_up_window(
        &self,
        is_direct_question: bool,
        turn_count: u32,
        score: f32,
    ) -> f32 {
        let ask_term = if is_direct_question {
            self.follow_up_ask_bonus_sec
        } else {
            0.0
        };
        let mom_term = self.follow_up_momentum_bonus_sec * Self::momentum(turn_count);
        let conf_term = self.follow_up_confidence_bonus_sec * (score - 0.5);
        let raw = self.follow_up_base_sec + ask_term + mom_term + conf_term;
        let min_sec = self.follow_up_min_sec.max(0.01);
        let max_sec = self.follow_up_max_sec.max(min_sec);
        raw.clamp(min_sec, max_sec)
    }

    /// Tier 2 (noise/filler) + Tier 3 (explicit/soft closing with Adjacency-Pair Guardrail)
    /// + inquiry/conversational classification.
    pub fn classify_user_utterance(
        &self,
        text: &str,
        prev_assistant_act: Option<AssistantDialogueAct>,
        in_follow_up: bool,
        _turn_count: u32,
    ) -> UserUtteranceClassification {
        let trimmed = text.trim();
        let norm = normalize_text(trimmed);

        if norm.is_empty() {
            return UserUtteranceClassification {
                act: UserDialogueAct::NoiseOrFiller,
                is_noise_or_filler: true,
                ..Default::default()
            };
        }

        let words: Vec<&str> = norm.split_whitespace().collect();
        let word_count = words.len();

        // Tier 2: noise / single-interjection filler check (especially in FollowUp).
        if is_noise_or_filler_tokens(&norm, &words, in_follow_up) {
            return UserUtteranceClassification {
                act: UserDialogueAct::NoiseOrFiller,
                is_noise_or_filler: true,
                ..Default::default()
            };
        }

        // Tier 3: Immediate stop words -> always silent ExplicitClosing.
        if is_immediate_stop_phrase(&norm) {
            return UserUtteranceClassification {
                act: UserDialogueAct::ClosingExplicit,
                is_closing: true,
                is_immediate_stop: true,
                is_polite_closing: false,
                closing_ack_phrase: None,
                ..Default::default()
            };
        }

        // Tier 3: Explicit polite closing phrases.
        if let Some(ack) = match_explicit_polite_closing(&norm, word_count) {
            return UserUtteranceClassification {
                act: UserDialogueAct::ClosingExplicit,
                is_closing: true,
                is_immediate_stop: false,
                is_polite_closing: true,
                closing_ack_phrase: Some(ack.to_string()),
                ..Default::default()
            };
        }

        // Tier 3 + Adjacency-Pair Guardrail: Soft closing words (<= 4 words).
        // NEVER close when previous assistant_act was DirectQuestion or OpenOffer.
        let prev_expects_answer = matches!(
            prev_assistant_act,
            Some(AssistantDialogueAct::DirectQuestion | AssistantDialogueAct::OpenOffer)
        );
        if word_count <= 4 && !prev_expects_answer {
            if let Some(ack) = match_soft_closing(&norm) {
                return UserUtteranceClassification {
                    act: UserDialogueAct::ClosingSoft,
                    is_closing: true,
                    is_immediate_stop: false,
                    is_polite_closing: true,
                    closing_ack_phrase: Some(ack.to_string()),
                    ..Default::default()
                };
            }
        }

        // Question / Follow-up inquiry.
        if trimmed.contains('?') || is_inquiry_phrase(&norm, &words) {
            return UserUtteranceClassification {
                act: UserDialogueAct::QuestionOrFollowUp,
                ..Default::default()
            };
        }

        UserUtteranceClassification {
            act: UserDialogueAct::ConversationalOrConfirmation,
            ..Default::default()
        }
    }

    pub fn classify_assistant_utterance(&self, text: &str) -> AssistantDialogueAct {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return AssistantDialogueAct::InformativeAnswer;
        }
        let norm = normalize_text(trimmed);
        let tokens: Vec<&str> = norm.split_whitespace().collect();
        let word_count = tokens.len();

        if trimmed.ends_with('?')
            || trimmed.contains('?')
            || has_any_phrase(
                &tokens,
                &[
                    "уточни",
                    "уточните",
                    "какой вариант",
                    "подскажи какой",
                    "подскажите какой",
                    "скажи какой",
                    "скажите какой",
                ],
            )
        {
            return AssistantDialogueAct::DirectQuestion;
        }

        if has_any_phrase(
            &tokens,
            &[
                "могу также",
                "если хочешь",
                "если хотите",
                "могу еще",
                "рассказать подробнее",
                "могу помочь",
            ],
        ) {
            return AssistantDialogueAct::OpenOffer;
        }

        let is_farewell_poka = tokens.last() == Some(&"пока");
        if word_count <= 6
            && (is_farewell_poka
                || has_any_phrase(
                    &tokens,
                    &[
                        "пожалуйста",
                        "до связи",
                        "спокойной ночи",
                        "обращайся",
                        "обращайтесь",
                        "всего доброго",
                        "хорошего дня",
                        "хорошего вечера",
                    ],
                ))
        {
            return AssistantDialogueAct::Farewell;
        }

        if word_count <= 5
            && has_any_phrase(
                &tokens,
                &["готово", "сделал", "сделала", "выполнено", "принято", "окей"],
            )
        {
            return AssistantDialogueAct::TaskAcknowledgment;
        }

        AssistantDialogueAct::InformativeAnswer
    }

    pub fn decide_pre_announce(
        &self,
        user_act: UserDialogueAct,
        llm_directive: Option<LlmDirective>,
        assistant_text_so_far: &str,
        session: &DialogueSessionState,
        is_local_command: bool,
    ) -> ContinuationDecision {
        let assistant_act = if assistant_text_so_far.trim().is_empty() {
            match llm_directive {
                Some(LlmDirective::Ask) => AssistantDialogueAct::DirectQuestion,
                Some(LlmDirective::End) => AssistantDialogueAct::Farewell,
                _ => AssistantDialogueAct::InformativeAnswer,
            }
        } else {
            self.classify_assistant_utterance(assistant_text_so_far)
        };
        self.decide_post_turn(
            user_act,
            assistant_act,
            llm_directive,
            session,
            is_local_command,
        )
    }

    pub fn decide_realtime_pre_announce(
        &self,
        user_act: UserDialogueAct,
        session: &DialogueSessionState,
        is_local_command: bool,
    ) -> ContinuationDecision {
        // In VoicePipelineMode::Realtime we don't have full assistant text on the first audio chunk.
        // Assume InformativeAnswer unless hard overrides already force CLOSE.
        self.decide_post_turn(
            user_act,
            AssistantDialogueAct::InformativeAnswer,
            None,
            session,
            is_local_command,
        )
    }

    pub fn decide_post_turn(
        &self,
        user_act: UserDialogueAct,
        assistant_act: AssistantDialogueAct,
        llm_directive: Option<LlmDirective>,
        session: &DialogueSessionState,
        is_local_command: bool,
    ) -> ContinuationDecision {
        // Hard Override 1: Mode == Off
        if self.mode == DialogueMode::Off {
            return ContinuationDecision {
                should_continue: false,
                score: 0.0,
                follow_up_window_sec: self.follow_up_min_sec,
                close_reason: Some(CloseReason::ModeOff),
            };
        }

        // Hard Override 3: Explicit user closing
        if user_act == UserDialogueAct::ClosingExplicit {
            return ContinuationDecision {
                should_continue: false,
                score: 0.0,
                follow_up_window_sec: self.follow_up_min_sec,
                close_reason: Some(CloseReason::ExplicitClosing),
            };
        }

        // Hard Override 4: One-shot local command from IDLE (turn_count <= 1)
        if is_local_command && session.turn_count <= 1 {
            return ContinuationDecision {
                should_continue: false,
                score: 0.0,
                follow_up_window_sec: self.follow_up_min_sec,
                close_reason: Some(CloseReason::LocalCommandOneShot),
            };
        }

        // Hard Override 5: LLM directive == End
        if llm_directive == Some(LlmDirective::End) {
            return ContinuationDecision {
                should_continue: false,
                score: 0.0,
                follow_up_window_sec: self.follow_up_min_sec,
                close_reason: Some(CloseReason::LlmEnded),
            };
        }

        // Hard Override 2: QuestionOnly mode continues ONLY on DirectQuestion or [[D:ASK]]
        let is_direct_question = assistant_act == AssistantDialogueAct::DirectQuestion
            || llm_directive == Some(LlmDirective::Ask);
        if self.mode == DialogueMode::QuestionOnly && !is_direct_question {
            let reason = if user_act == UserDialogueAct::ClosingSoft {
                CloseReason::SoftClosing
            } else {
                CloseReason::LlmEnded
            };
            return ContinuationDecision {
                should_continue: false,
                score: 0.0,
                follow_up_window_sec: self.follow_up_min_sec,
                close_reason: Some(reason),
            };
        }

        let s_llm = match llm_directive {
            Some(LlmDirective::Ask) => 1.0,
            Some(LlmDirective::Continue) => 0.45,
            Some(LlmDirective::End) => -1.0,
            None => 0.0,
        };
        let s_asst = match assistant_act {
            AssistantDialogueAct::DirectQuestion => 1.0,
            AssistantDialogueAct::OpenOffer => 0.55,
            AssistantDialogueAct::InformativeAnswer => 0.35,
            AssistantDialogueAct::TaskAcknowledgment => -0.15,
            AssistantDialogueAct::Farewell => -1.0,
        };
        let s_user = match user_act {
            UserDialogueAct::QuestionOrFollowUp => 0.50,
            UserDialogueAct::ConversationalOrConfirmation => 0.25,
            UserDialogueAct::ClosingSoft => -0.85,
            UserDialogueAct::ClosingExplicit => -1.0,
            UserDialogueAct::NoiseOrFiller => -0.50,
        };

        let m_t = Self::momentum(session.turn_count);
        let p_noise = Self::noise_penalty(session.consecutive_rejected);

        let z_t = self.w0
            + self.w_llm * s_llm
            + self.w_asst * s_asst
            + self.w_user * s_user
            + self.w_mom * m_t
            - self.w_pen * p_noise;
        let score = 1.0_f32 / (1.0_f32 + (-z_t).exp());
        let should_continue = score >= self.tau_cont;
        let window_sec =
            self.compute_follow_up_window(is_direct_question, session.turn_count, score);

        let close_reason = if should_continue {
            None
        } else if user_act == UserDialogueAct::ClosingSoft {
            Some(CloseReason::SoftClosing)
        } else if user_act == UserDialogueAct::NoiseOrFiller {
            Some(CloseReason::NoiseRejected)
        } else {
            Some(CloseReason::LlmEnded)
        };

        ContinuationDecision {
            should_continue,
            score,
            follow_up_window_sec: window_sec,
            close_reason,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DialogueDirectiveFilter {
    at_start: bool,
    buf: String,
    trim_next_ws: bool,
    last_was_ws: bool,
    directive: Option<LlmDirective>,
}

impl Default for DialogueDirectiveFilter {
    fn default() -> Self {
        Self::new()
    }
}

impl DialogueDirectiveFilter {
    const MAX_PREFIX_BUF: usize = 24;
    const TAGS: [(&'static str, LlmDirective); 3] = [
        ("[[D:ASK]]", LlmDirective::Ask),
        ("[[D:CONT]]", LlmDirective::Continue),
        ("[[D:END]]", LlmDirective::End),
    ];

    pub fn new() -> Self {
        Self {
            at_start: true,
            buf: String::new(),
            trim_next_ws: false,
            last_was_ws: true,
            directive: None,
        }
    }

    pub fn directive(&self) -> Option<LlmDirective> {
        self.directive
    }

    fn match_tag_prefix(text: &str) -> Option<(LlmDirective, &str)> {
        for &(tag, dir) in &Self::TAGS {
            if let Some(rest) = text.strip_prefix(tag) {
                return Some((dir, rest));
            }
        }
        None
    }

    fn could_be_tag_prefix(text: &str) -> bool {
        Self::TAGS.iter().any(|(tag, _)| tag.starts_with(text))
    }

    fn emit(&mut self, out: &mut String, text: &str) {
        if text.is_empty() {
            return;
        }
        out.push_str(text);
        if let Some(last) = text.chars().last() {
            self.last_was_ws = last.is_whitespace();
        }
    }

    pub fn push(&mut self, chunk: &str) -> String {
        if chunk.is_empty() {
            return String::new();
        }
        let mut work = std::mem::take(&mut self.buf);
        work.push_str(chunk);
        let mut out = String::new();
        let mut slice = work.as_str();

        while !slice.is_empty() {
            if self.trim_next_ws {
                let trimmed = slice.trim_start_matches([' ', '\t', '\r', '\n']);
                if trimmed.is_empty() {
                    break;
                }
                self.trim_next_ws = false;
                slice = trimmed;
            }

            if self.at_start {
                let trimmed = slice.trim_start_matches([' ', '\t', '\r', '\n']);
                if trimmed.is_empty() {
                    if slice.len() < Self::MAX_PREFIX_BUF {
                        self.buf.push_str(slice);
                        break;
                    }
                    self.at_start = false;
                    self.emit(&mut out, slice);
                    break;
                }
                if trimmed.starts_with('[') {
                    if let Some((dir, rest)) = Self::match_tag_prefix(trimmed) {
                        self.directive = Some(dir);
                        self.trim_next_ws = true;
                        slice = rest;
                        continue;
                    }
                    if Self::could_be_tag_prefix(trimmed) && slice.len() < Self::MAX_PREFIX_BUF {
                        self.buf.push_str(slice);
                        break;
                    }
                }
                let ws_len = slice.len() - trimmed.len();
                self.at_start = false;
                if ws_len > 0 {
                    self.emit(&mut out, &slice[..ws_len]);
                    slice = trimmed;
                    continue;
                }
            }

            let Some(pos) = slice.find('[') else {
                self.emit(&mut out, slice);
                break;
            };
            if pos > 0 {
                self.emit(&mut out, &slice[..pos]);
                slice = &slice[pos..];
            }
            if let Some((dir, rest)) = Self::match_tag_prefix(slice) {
                self.directive = Some(dir);
                if self.last_was_ws {
                    self.trim_next_ws = true;
                }
                slice = rest;
                continue;
            }
            if Self::could_be_tag_prefix(slice) {
                self.buf.push_str(slice);
                break;
            }
            self.emit(&mut out, "[");
            slice = &slice[1..];
        }

        out
    }

    /// Flushes any buffered prefix bytes at end-of-item/turn so short non-directive text
    /// starting with `[` is never lost, while keeping mid-turn tag scanning active for later parts.
    pub fn finish(&mut self) -> String {
        if self.buf.is_empty() {
            return String::new();
        }
        let rem = std::mem::take(&mut self.buf);
        self.at_start = false;
        if let Some(last) = rem.chars().last() {
            self.last_was_ws = last.is_whitespace();
        }
        rem
    }

    pub fn flush(&mut self) -> String {
        self.finish()
    }
}

/// Streaming filter that strips `[[CHOICES:{...}]]` blocks from assistant output
/// (so they are never spoken by TTS or shown as raw JSON) and parses them into
/// structured `TranscriptChoices` for interactive rendering in the chat UI.
#[derive(Debug, Clone, Default)]
pub struct ChoiceBlockFilter {
    pending: String,
    in_block: bool,
    block_buf: String,
    choices: Option<crate::state::TranscriptChoices>,
}

impl ChoiceBlockFilter {
    const OPEN_TAG: &'static str = "[[CHOICES:";
    const CLOSE_TAG: &'static str = "]]";

    pub fn new() -> Self {
        Self::default()
    }

    pub fn choices(&self) -> Option<crate::state::TranscriptChoices> {
        self.choices.clone()
    }

    pub fn push(&mut self, chunk: &str) -> String {
        if chunk.is_empty() {
            return String::new();
        }
        let mut visible = String::new();

        if self.in_block {
            self.block_buf.push_str(chunk);
            if let Some(end_idx) = self.block_buf.find(Self::CLOSE_TAG) {
                let json_part = self.block_buf[..end_idx].trim().to_string();
                let trailing = self.block_buf[end_idx + Self::CLOSE_TAG.len()..].to_string();
                self.block_buf.clear();
                self.in_block = false;
                if let Some(parsed) = Self::parse_choices_json(&json_part) {
                    self.choices = Some(parsed);
                }
                if !trailing.is_empty() {
                    let more = self.push(&trailing);
                    visible.push_str(&more);
                }
            }
        } else if !self.pending.is_empty() {
            self.pending.push_str(chunk);
            let pending = std::mem::take(&mut self.pending);
            let out = self.process_plain(&pending);
            visible.push_str(&out);
        } else {
            let out = self.process_plain(chunk);
            visible.push_str(&out);
        }

        visible
    }

    fn process_plain(&mut self, text: &str) -> String {
        let mut visible = String::new();
        let mut slice = text;

        while !slice.is_empty() {
            if self.in_block {
                let tail = self.push(slice);
                visible.push_str(&tail);
                break;
            }

            let Some(pos) = slice.find('[') else {
                visible.push_str(slice);
                break;
            };

            visible.push_str(&slice[..pos]);
            let after = &slice[pos..];

            if let Some(after_tag) = after.strip_prefix(Self::OPEN_TAG) {
                self.in_block = true;
                slice = after_tag;
            } else if Self::OPEN_TAG.starts_with(after) {
                self.pending.push_str(after);
                break;
            } else {
                // Not our tag; emit the '[' and continue scanning
                visible.push('[');
                slice = &after[1..];
            }
        }

        visible
    }

    pub fn finish(&mut self) -> String {
        if self.in_block {
            self.in_block = false;
            let raw = std::mem::take(&mut self.block_buf);
            let trimmed = raw.trim().trim_end_matches(']').trim();
            if let Some(parsed) = Self::parse_choices_json(trimmed) {
                self.choices = Some(parsed);
            }
            return String::new();
        }
        std::mem::take(&mut self.pending)
    }

    fn parse_choices_json(raw: &str) -> Option<crate::state::TranscriptChoices> {
        let val: serde_json::Value = serde_json::from_str(raw).ok()?;
        let obj = val.as_object()?;
        let question = obj
            .get("question")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let allow_custom = obj
            .get("allow_custom")
            .or_else(|| obj.get("allowCustom"))
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let arr = obj.get("options").and_then(|v| v.as_array())?;
        let mut options = Vec::new();
        for item in arr {
            if let Some(s) = item.as_str() {
                let lbl = s.trim();
                if !lbl.is_empty() {
                    options.push(crate::state::ChoiceOption {
                        label: lbl.to_string(),
                        description: None,
                    });
                }
            } else if let Some(o) = item.as_object() {
                let lbl = o
                    .get("label")
                    .or_else(|| o.get("title"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                if !lbl.is_empty() {
                    let desc = o
                        .get("description")
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    options.push(crate::state::ChoiceOption {
                        label: lbl.to_string(),
                        description: desc,
                    });
                }
            }
        }
        if options.is_empty() {
            return None;
        }
        Some(crate::state::TranscriptChoices {
            question,
            options,
            allow_custom,
        })
    }
}

fn normalize_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = true;
    for ch in raw.chars() {
        let lower = match ch {
            'Ё' | 'ё' => 'е',
            other => other,
        };
        for lc in lower.to_lowercase() {
            if lc.is_alphanumeric() {
                out.push(lc);
                prev_space = false;
            } else if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        }
    }
    out.trim().to_string()
}

fn is_noise_or_filler_tokens(norm: &str, words: &[&str], in_follow_up: bool) -> bool {
    const FILLERS: &[&str] = &["а", "э", "ээ", "эээ", "м", "мм", "ммм", "хм", "угу", "ага", "ну"];
    if words.len() == 1 && FILLERS.contains(&norm) {
        return true;
    }
    if in_follow_up && words.iter().all(|w| FILLERS.contains(w)) {
        return true;
    }
    false
}

fn is_immediate_stop_phrase(norm: &str) -> bool {
    matches!(
        norm,
        "отбой"
            | "хватит"
            | "достаточно"
            | "закрывай"
            | "закрой диалог"
            | "заверши диалог"
            | "стоп диалог"
            | "свободна"
            | "свободен"
    )
}

fn match_explicit_polite_closing(norm: &str, word_count: usize) -> Option<&'static str> {
    if word_count > 5 {
        return None;
    }
    if matches!(
        norm,
        "пока" | "до связи" | "до встречи" | "увидимся" | "бывай"
    ) {
        return Some("До связи!");
    }
    if matches!(norm, "спокойной ночи" | "доброй ночи") {
        return Some("Спокойной ночи!");
    }
    if matches!(
        norm,
        "спасибо все"
            | "все спасибо"
            | "на этом все"
            | "понял спасибо"
            | "поняла спасибо"
            | "спасибо большое"
            | "благодарю"
            | "большое спасибо"
            | "спасибо пока"
            | "ладно спасибо"
            | "хорошо спасибо"
            | "ок спасибо"
            | "окей спасибо"
            | "все пока"
    ) {
        return Some("Пожалуйста!");
    }
    None
}

fn match_soft_closing(norm: &str) -> Option<&'static str> {
    if matches!(
        norm,
        "спасибо" | "понял" | "поняла" | "ясно" | "понятно" | "ок" | "окей" | "ладно" | "хорошо"
    ) {
        Some("Пожалуйста!")
    } else {
        None
    }
}

fn is_inquiry_phrase(norm: &str, words: &[&str]) -> bool {
    let Some(first) = words.first().copied() else {
        return false;
    };
    matches!(
        first,
        "а" | "почему"
            | "как"
            | "где"
            | "когда"
            | "кто"
            | "что"
            | "зачем"
            | "сколько"
            | "какой"
            | "какая"
            | "какое"
            | "какие"
            | "расскажи"
            | "объясни"
            | "подскажи"
            | "покажи"
            | "проверь"
    ) || norm.starts_with("а что")
        || norm.starts_with("а как")
        || norm.starts_with("а если")
}

fn has_any_phrase(tokens: &[&str], needles: &[&str]) -> bool {
    needles.iter().any(|needle| {
        let needle_tokens: Vec<&str> = needle.split_whitespace().collect();
        if needle_tokens.is_empty() || needle_tokens.len() > tokens.len() {
            return false;
        }
        tokens
            .windows(needle_tokens.len())
            .any(|w| w == needle_tokens.as_slice())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_policy_all_eight_scenarios() {
        let policy = DialogueContinuationPolicy::default();

        // 1. Informative answer without '?' -> continue (Local [[D:CONT]] and Realtime None)
        let s1 = DialogueSessionState {
            turn_count: 1,
            ..Default::default()
        };
        let d_local = policy.decide_post_turn(
            UserDialogueAct::QuestionOrFollowUp,
            AssistantDialogueAct::InformativeAnswer,
            Some(LlmDirective::Continue),
            &s1,
            false,
        );
        assert!(d_local.should_continue);
        assert!(d_local.score > 0.85);
        assert!(d_local.close_reason.is_none());

        let d_rt = policy.decide_post_turn(
            UserDialogueAct::QuestionOrFollowUp,
            AssistantDialogueAct::InformativeAnswer,
            None,
            &s1,
            false,
        );
        assert!(d_rt.should_continue);
        assert!(d_rt.score > 0.75);

        // 2. Direct question -> extended follow-up window (~6.5-8.0s)
        let d_ask = policy.decide_post_turn(
            UserDialogueAct::ConversationalOrConfirmation,
            AssistantDialogueAct::DirectQuestion,
            Some(LlmDirective::Ask),
            &s1,
            false,
        );
        assert!(d_ask.should_continue);
        assert!(
            (6.5..=8.0).contains(&d_ask.follow_up_window_sec),
            "expected direct question window in 6.5..=8.0s, got {}",
            d_ask.follow_up_window_sec
        );

        // 3. Explicit farewell -> close
        let cls_exp = policy.classify_user_utterance("понял, спасибо", None, true, 2);
        assert_eq!(cls_exp.act, UserDialogueAct::ClosingExplicit);
        assert!(cls_exp.is_closing);
        let d_exp = policy.decide_post_turn(
            cls_exp.act,
            AssistantDialogueAct::InformativeAnswer,
            None,
            &s1,
            false,
        );
        assert!(!d_exp.should_continue);
        assert_eq!(d_exp.close_reason, Some(CloseReason::ExplicitClosing));

        // 4. Soft closing after informative answer -> close
        let cls_soft = policy.classify_user_utterance(
            "спасибо",
            Some(AssistantDialogueAct::InformativeAnswer),
            true,
            2,
        );
        assert_eq!(cls_soft.act, UserDialogueAct::ClosingSoft);
        let d_soft = policy.decide_post_turn(
            cls_soft.act,
            AssistantDialogueAct::InformativeAnswer,
            None,
            &s1,
            false,
        );
        assert!(!d_soft.should_continue);
        assert_eq!(d_soft.close_reason, Some(CloseReason::SoftClosing));

        // 5. Adjacency-Pair Guardrail: "хорошо"/"ок" after DirectQuestion -> NEVER close
        let cls_guard = policy.classify_user_utterance(
            "хорошо",
            Some(AssistantDialogueAct::DirectQuestion),
            true,
            2,
        );
        assert_eq!(cls_guard.act, UserDialogueAct::ConversationalOrConfirmation);
        assert!(!cls_guard.is_closing);

        let cls_guard_ok = policy.classify_user_utterance(
            "ок",
            Some(AssistantDialogueAct::OpenOffer),
            true,
            2,
        );
        assert_eq!(
            cls_guard_ok.act,
            UserDialogueAct::ConversationalOrConfirmation
        );
        assert!(!cls_guard_ok.is_closing);

        // 6. Local command from IDLE (turn_count == 1) -> close
        let d_local_cmd = policy.decide_post_turn(
            UserDialogueAct::ConversationalOrConfirmation,
            AssistantDialogueAct::TaskAcknowledgment,
            None,
            &s1,
            true,
        );
        assert!(!d_local_cmd.should_continue);
        assert_eq!(
            d_local_cmd.close_reason,
            Some(CloseReason::LocalCommandOneShot)
        );

        // 7. Follow-up window growth with momentum m(t)
        let s5 = DialogueSessionState {
            turn_count: 5,
            ..Default::default()
        };
        let d_turn1 = policy.decide_post_turn(
            UserDialogueAct::ConversationalOrConfirmation,
            AssistantDialogueAct::InformativeAnswer,
            None,
            &s1,
            false,
        );
        let d_turn5 = policy.decide_post_turn(
            UserDialogueAct::ConversationalOrConfirmation,
            AssistantDialogueAct::InformativeAnswer,
            None,
            &s5,
            false,
        );
        assert!(d_turn5.follow_up_window_sec > d_turn1.follow_up_window_sec);

        // 8. Noise penalty p_noise reduces score
        let s_pen = DialogueSessionState {
            turn_count: 1,
            consecutive_rejected: 2,
            ..Default::default()
        };
        let d_pen = policy.decide_post_turn(
            UserDialogueAct::ConversationalOrConfirmation,
            AssistantDialogueAct::InformativeAnswer,
            None,
            &s_pen,
            false,
        );
        assert!(d_pen.score < d_turn1.score);
    }

    #[test]
    fn test_directive_filter_utf8_and_edge_cases() {
        // 1-byte chunking of "[[D:END]] Привет"
        let mut f = DialogueDirectiveFilter::new();
        let input = "[[D:END]] Привет";
        let mut out = String::new();
        for ch in input.chars() {
            let mut buf = [0u8; 4];
            let s = ch.encode_utf8(&mut buf);
            out.push_str(&f.push(s));
        }
        out.push_str(&f.finish());
        assert_eq!(f.directive(), Some(LlmDirective::End));
        assert_eq!(out, "Привет");

        // Non-directive starting with '['
        let mut f2 = DialogueDirectiveFilter::new();
        let mut out2 = String::new();
        out2.push_str(&f2.push("[1"));
        out2.push_str(&f2.push("] Пункт"));
        out2.push_str(&f2.finish());
        assert_eq!(f2.directive(), None);
        assert_eq!(out2, "[1] Пункт");

        // Short '[' text flushed on finish()
        let mut f3 = DialogueDirectiveFilter::new();
        let mut out3 = f3.push("[[D:");
        assert!(out3.is_empty());
        out3.push_str(&f3.finish());
        assert_eq!(f3.directive(), None);
        assert_eq!(out3, "[[D:");

        // No tag at all
        let mut f4 = DialogueDirectiveFilter::new();
        let out4 = f4.push("Обычный текст без тега");
        assert_eq!(f4.directive(), None);
        assert_eq!(out4, "Обычный текст без тега");

        // Leading whitespace / newlines before [[D:CONT]] / [[D:END]] (including split chunks)
        let mut f5 = DialogueDirectiveFilter::new();
        let mut out5 = String::new();
        for ch in "  \n[[D:CONT]]  Привет!".chars() {
            let mut buf = [0u8; 4];
            out5.push_str(&f5.push(ch.encode_utf8(&mut buf)));
        }
        out5.push_str(&f5.finish());
        assert_eq!(f5.directive(), Some(LlmDirective::Continue));
        assert_eq!(out5, "Привет!");

        let mut f6 = DialogueDirectiveFilter::new();
        let mut out6 = f6.push("\n[[D:END]]\nПока!");
        out6.push_str(&f6.finish());
        assert_eq!(f6.directive(), Some(LlmDirective::End));
        assert_eq!(out6, "Пока!");

        // Preserve leading spaces before non-directive text starting with '['
        let mut f7 = DialogueDirectiveFilter::new();
        let mut out7 = f7.push("  [1]");
        out7.push_str(&f7.push(" Пункт"));
        out7.push_str(&f7.finish());
        assert_eq!(f7.directive(), None);
        assert_eq!(out7, "  [1] Пункт");
    }

    #[test]
    fn test_directive_filter_strips_mid_string_and_multipart_tags() {
        // Multi-part assistant reply with [[D:CONT]] in part 1 and [[D:END]] in part 2
        // (including finish() between parts and mid-tag chunk split).
        let mut f = DialogueDirectiveFilter::new();
        let mut out = String::new();
        out.push_str(&f.push("[[D:CONT]] Запускаю фоновый поиск и запущу его."));
        out.push_str(&f.finish());
        assert_eq!(f.directive(), Some(LlmDirective::Continue));

        out.push_str(&f.push("\n\n[[D:"));
        out.push_str(&f.push("END]] Взялся за поиск."));
        out.push_str(&f.finish());
        assert_eq!(f.directive(), Some(LlmDirective::End));
        assert_eq!(out, "Запускаю фоновый поиск и запущу его.\n\nВзялся за поиск.");
        assert!(!out.contains("[[D:"));

        // Char-by-char streaming of mid-string [[D:ASK]] and non-directive brackets
        let mut f2 = DialogueDirectiveFilter::new();
        let mut out2 = String::new();
        for ch in "[[D:CONT]] Пункт [1].\n\n[[D:ASK]] Продолжаем?".chars() {
            let mut buf = [0u8; 4];
            out2.push_str(&f2.push(ch.encode_utf8(&mut buf)));
        }
        out2.push_str(&f2.finish());
        assert_eq!(f2.directive(), Some(LlmDirective::Ask));
        assert_eq!(out2, "Пункт [1].\n\nПродолжаем?");
    }

    #[test]
    fn test_classify_assistant_word_boundaries_and_poka_guard() {
        let policy = DialogueContinuationPolicy::default();

        assert_eq!(
            policy.classify_assistant_utterance("Я покажу тебе пример."),
            AssistantDialogueAct::InformativeAnswer
        );
        assert_eq!(
            policy.classify_assistant_utterance("Пока что данных нет."),
            AssistantDialogueAct::InformativeAnswer
        );
        assert_eq!(
            policy.classify_assistant_utterance("Никакой ошибки нет."),
            AssistantDialogueAct::InformativeAnswer
        );
        assert_eq!(
            policy.classify_assistant_utterance("До связи!"),
            AssistantDialogueAct::Farewell
        );
        assert_eq!(
            policy.classify_assistant_utterance("Хорошо, пока!"),
            AssistantDialogueAct::Farewell
        );
        assert_eq!(
            policy.classify_assistant_utterance("Какой вариант выбрать?"),
            AssistantDialogueAct::DirectQuestion
        );
    }

    #[test]
    fn test_tightened_followup_defaults_and_no_false_direct_questions() {
        let policy = DialogueContinuationPolicy::default();
        assert_eq!(policy.follow_up_min_sec, 3.0);
        assert_eq!(policy.follow_up_base_sec, 4.0);
        assert_eq!(policy.follow_up_ask_bonus_sec, 3.0);
        assert_eq!(policy.follow_up_max_sec, 8.0);

        let s1 = DialogueSessionState {
            turn_count: 1,
            ..Default::default()
        };
        let s5 = DialogueSessionState {
            turn_count: 5,
            ..Default::default()
        };
        let d_normal_t1 = policy.decide_post_turn(
            UserDialogueAct::QuestionOrFollowUp,
            AssistantDialogueAct::InformativeAnswer,
            Some(LlmDirective::Continue),
            &s1,
            false,
        );
        let d_normal_t5 = policy.decide_post_turn(
            UserDialogueAct::QuestionOrFollowUp,
            AssistantDialogueAct::InformativeAnswer,
            Some(LlmDirective::Continue),
            &s5,
            false,
        );
        assert!(
            (4.0..=4.6).contains(&d_normal_t1.follow_up_window_sec),
            "turn 1 normal window should be ~4.0-4.5s, got {}",
            d_normal_t1.follow_up_window_sec
        );
        assert!(
            (4.0..=4.6).contains(&d_normal_t5.follow_up_window_sec),
            "turn 5 normal window should stay predictable (~4.0-4.5s), got {}",
            d_normal_t5.follow_up_window_sec
        );

        let d_question = policy.decide_post_turn(
            UserDialogueAct::ConversationalOrConfirmation,
            AssistantDialogueAct::DirectQuestion,
            Some(LlmDirective::Ask),
            &s5,
            false,
        );
        assert!(
            (6.5..=8.0).contains(&d_question.follow_up_window_sec),
            "direct question window should be in 6.5..=8.0s, got {}",
            d_question.follow_up_window_sec
        );

        // Affirmative phrases without '?' containing broad words must NOT trigger DirectQuestion
        for phrase in [
            "Вот какой отличный результат получился.",
            "Я включил ту музыку, какую ты просил.",
            "Чтобы запустить сервис, достаточно нажать кнопку.",
            "Можешь спокойно продолжить работу позже.",
            "Мне удалось сделать это за пару секунд.",
        ] {
            assert_eq!(
                policy.classify_assistant_utterance(phrase),
                AssistantDialogueAct::InformativeAnswer,
                "false DirectQuestion on affirmative phrase: {phrase}"
            );
        }

        // OpenOffer ("если хочешь") must no longer be shadowed by DirectQuestion
        assert_eq!(
            policy.classify_assistant_utterance("Если хочешь, я расскажу подробнее."),
            AssistantDialogueAct::OpenOffer
        );
        // Real questions with '?' and explicit clarification prompts remain DirectQuestion
        assert_eq!(
            policy.classify_assistant_utterance("Хочешь, я поставлю таймер?"),
            AssistantDialogueAct::DirectQuestion
        );
        assert_eq!(
            policy.classify_assistant_utterance("Уточни, пожалуйста, название города."),
            AssistantDialogueAct::DirectQuestion
        );
    }

    #[test]
    fn choice_block_filter_strips_and_parses_streamed_choices() {
        let mut f = ChoiceBlockFilter::new();
        let chunks = [
            "Могу предложить два варианта. ",
            "[[CHO",
            "ICES:{\"question\":\"Что выбрать?\",\"allow_custom\":true,",
            "\"options\":[{\"label\":\"Комедия\",\"description\":\"Лёгкий фильм\"},\"Триллер\"]}",
            "]] ",
        ];
        let mut visible = String::new();
        for c in chunks {
            visible.push_str(&f.push(c));
        }
        visible.push_str(&f.finish());
        assert_eq!(visible.trim(), "Могу предложить два варианта.");
        let choices = f.choices().expect("choices parsed");
        assert_eq!(choices.question.as_deref(), Some("Что выбрать?"));
        assert!(choices.allow_custom);
        assert_eq!(choices.options.len(), 2);
        assert_eq!(choices.options[0].label, "Комедия");
        assert_eq!(
            choices.options[0].description.as_deref(),
            Some("Лёгкий фильм")
        );
        assert_eq!(choices.options[1].label, "Триллер");
    }

    #[test]
    fn choice_block_filter_preserves_normal_brackets() {
        let mut f = ChoiceBlockFilter::new();
        let mut out = String::new();
        out.push_str(&f.push("Шаг [1] выполнен, "));
        out.push_str(&f.push("см. [[заметку]] и [другое]."));
        out.push_str(&f.finish());
        assert_eq!(out, "Шаг [1] выполнен, см. [[заметку]] и [другое].");
        assert!(f.choices().is_none());
    }
}
