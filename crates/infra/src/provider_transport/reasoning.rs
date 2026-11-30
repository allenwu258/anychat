use anychat_core::{ModelTokenLimits, ReasoningKind, RunError, DEFAULT_OUTPUT_TOKENS};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ReasoningOptions {
    decode: Option<Decode>,
    request: Option<Request>,
    budget_tokens: Option<u32>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Decode {
    LeadingThinkTag,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Request {
    Summary,
    Adaptive,
    Budget,
    IncludeThoughts,
    Think,
}

impl ReasoningOptions {
    pub fn parse(protocol: &str, options: &Value) -> Option<Self> {
        let Some(value) = options.get("reasoning") else {
            return Some(Self::default());
        };
        let settings: Self = serde_json::from_value(value.clone()).ok()?;
        if settings.decode.is_some() && protocol != "openai_chat_completions" {
            return None;
        }
        let valid = matches!(
            (settings.request, protocol, settings.budget_tokens),
            (
                Some(Request::Budget),
                "anthropic_messages",
                Some(1024..=65535)
            ) | (None, _, None)
                | (Some(Request::Summary), "openai_responses", None)
                | (Some(Request::Adaptive), "anthropic_messages", None)
                | (
                    Some(Request::IncludeThoughts),
                    "gemini_generate_content",
                    None
                )
                | (Some(Request::Think), "ollama_chat", None)
        );
        valid.then_some(settings)
    }

    pub fn requested(self) -> bool {
        self.request.is_some()
    }

    pub fn output_limit(
        self,
        requested: Option<u32>,
        limits: ModelTokenLimits,
    ) -> Result<Option<u32>, RunError> {
        let Some(budget) = self.budget_tokens else {
            return Ok(requested);
        };
        let maximum = limits
            .output
            .unwrap_or(65536)
            .min(
                limits
                    .shared
                    .map_or(65536, |window| window.saturating_sub(1)),
            )
            .min(65536);
        let limit = requested.unwrap_or_else(|| (budget + DEFAULT_OUTPUT_TOKENS).min(maximum));
        if limit <= budget || limit > maximum {
            return Err(RunError::OutputBudgetInvalid);
        }
        Ok(Some(limit))
    }

    pub fn apply(self, body: &mut Value) {
        match self.request {
            Some(Request::Summary) => body["reasoning"] = json!({"summary": "auto"}),
            Some(Request::Adaptive) => body["thinking"] = json!({"type": "adaptive"}),
            Some(Request::Budget) => {
                body["thinking"] = json!({"type": "enabled", "budget_tokens": self.budget_tokens});
            }
            Some(Request::IncludeThoughts) => {
                body["generationConfig"]["thinkingConfig"]["includeThoughts"] = json!(true);
            }
            Some(Request::Think) => body["think"] = json!(true),
            None => {}
        }
    }

    pub fn leading_tag(self) -> LeadingThinkTag {
        if self.decode.is_some() {
            LeadingThinkTag::Prefix(String::new())
        } else {
            LeadingThinkTag::Answer
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum OutputFragment {
    Answer(String),
    Reasoning(ReasoningKind, String),
    ReasoningEnded,
}

#[derive(Debug)]
pub(crate) enum LeadingThinkTag {
    Prefix(String),
    Thinking(String),
    Answer,
}

impl LeadingThinkTag {
    const OPEN: &str = "<think>";
    const CLOSE: &str = "</think>";

    pub fn prefer_structured(&mut self, output: &mut Vec<OutputFragment>) {
        if let Self::Prefix(pending) = self {
            if !pending.is_empty() {
                output.push(OutputFragment::Answer(std::mem::take(pending)));
            }
            *self = Self::Answer;
        }
    }

    pub fn push(&mut self, delta: &str, output: &mut Vec<OutputFragment>) {
        match self {
            Self::Answer => output.push(OutputFragment::Answer(delta.to_owned())),
            Self::Prefix(pending) => {
                pending.push_str(delta);
                let trimmed = pending.trim_start();
                if let Some(rest) = trimmed.strip_prefix(Self::OPEN) {
                    let rest = rest.to_owned();
                    *self = Self::Thinking(String::new());
                    self.push(&rest, output);
                } else if pending.len() > 256 || !Self::OPEN.starts_with(trimmed) {
                    output.push(OutputFragment::Answer(std::mem::take(pending)));
                    *self = Self::Answer;
                }
            }
            Self::Thinking(pending) => {
                pending.push_str(delta);
                if let Some((thought, rest)) = pending.split_once(Self::CLOSE) {
                    if !thought.is_empty() {
                        output.push(OutputFragment::Reasoning(
                            ReasoningKind::Thinking,
                            thought.to_owned(),
                        ));
                    }
                    output.push(OutputFragment::ReasoningEnded);
                    if !rest.is_empty() {
                        output.push(OutputFragment::Answer(rest.to_owned()));
                    }
                    *self = Self::Answer;
                } else {
                    // Only a suffix that can still become the closing tag needs buffering.
                    let keep = (1..Self::CLOSE.len())
                        .rev()
                        .find(|&n| pending.ends_with(&Self::CLOSE[..n]))
                        .unwrap_or(0);
                    let retained = pending.split_off(pending.len() - keep);
                    let text = std::mem::replace(pending, retained);
                    if !text.is_empty() {
                        output.push(OutputFragment::Reasoning(ReasoningKind::Thinking, text));
                    }
                }
            }
        }
    }

    pub fn finish(&mut self, output: &mut Vec<OutputFragment>) {
        match std::mem::replace(self, Self::Answer) {
            Self::Prefix(text) if !text.is_empty() => output.push(OutputFragment::Answer(text)),
            Self::Thinking(text) if !text.is_empty() => {
                output.push(OutputFragment::Reasoning(ReasoningKind::Thinking, text));
            }
            _ => {}
        }
    }
}
