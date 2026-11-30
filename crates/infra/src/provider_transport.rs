mod reasoning;
pub(crate) use reasoning::{OutputFragment, ReasoningOptions};

use std::net::{IpAddr, SocketAddr};
use std::{collections::HashSet, time::Duration};

use anychat_core::{CatalogCandidate, ModelTokenLimits, RunUsage};
use reqwest::{header, Client, ClientBuilder, Method, Request, RequestBuilder, Response, Url};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

const MAX_JSON_BYTES: usize = 4 * 1024 * 1024;
const MAX_FRAME_BYTES: usize = 1024 * 1024;
const MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const MAX_STREAM_BYTES: usize = 16 * 1024 * 1024;
const MAX_CATALOG_PAGES: usize = 20;
const MAX_CATALOG_MODELS: usize = 2_000;
const PROVIDER_CHECK_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProviderCall {
    pub provider_id: String,
    pub model_id: String,
    pub upstream_model_id: String,
    pub provider_name: String,
    pub model_name: String,
    pub protocol: String,
    pub base_url: String,
    pub connection_kind: String,
    pub auth_kind: String,
    pub credential_slot_id: Option<String>,
    pub provider_revision: i64,
    pub model_route_revision: i64,
    pub remote_confirmed: bool,
    pub compat_options: Value,
    #[serde(default)]
    pub token_limits: ModelTokenLimits,
}

pub(crate) struct ChatInput {
    pub system_prompt: String,
    pub current_user: String,
    pub history: Vec<(String, String)>,
    pub max_output_tokens: Option<u32>,
    pub temperature: Option<f64>,
}

impl ChatInput {
    fn messages(&self) -> impl Iterator<Item = (&str, &str)> {
        self.history
            .iter()
            .flat_map(|(user, answer)| [("user", user.as_str()), ("assistant", answer.as_str())])
            .chain(std::iter::once(("user", self.current_user.as_str())))
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum TransportError {
    #[error("provider target is invalid")]
    InvalidTarget,
    #[error("provider target resolves to a prohibited address")]
    ProhibitedAddress,
    #[error("provider credential is missing")]
    MissingCredential,
    #[error("provider request was cancelled")]
    Cancelled,
    #[error("provider request timed out")]
    Timeout,
    #[error("provider returned an unsuccessful HTTP status")]
    HttpStatus(u16),
    #[error("provider response exceeds the configured size limit")]
    ResponseTooLarge,
    #[error("provider response could not be parsed")]
    InvalidResponse,
    #[error("provider response stream ended before its terminal frame")]
    Truncated,
    #[error("provider reported an upstream error")]
    Upstream,
    #[error("provider filtered the response")]
    Filtered,
    #[error("provider returned an unsupported content type")]
    UnsupportedContent,
    #[error("provider did not return any text")]
    EmptyResponse,
    #[error("provider transport failed")]
    Network,
}

pub(crate) fn normalize_base_url(
    value: &str,
    connection_kind: &str,
) -> Result<String, TransportError> {
    let parsed = Url::parse(value.trim()).map_err(|_| TransportError::InvalidTarget)?;
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || parsed.path().contains("..")
        || !parsed.path().starts_with('/')
    {
        return Err(TransportError::InvalidTarget);
    }
    match connection_kind {
        "local" => {
            if parsed.scheme() != "http"
                || parsed.host().is_none_or(|host| match host {
                    url::Host::Ipv4(address) => !(address.is_loopback() || address.is_private()),
                    url::Host::Ipv6(address) => {
                        !(address.is_loopback() || address.is_unique_local())
                    }
                    url::Host::Domain(_) => true,
                })
            {
                return Err(TransportError::InvalidTarget);
            }
        }
        "remote" if parsed.scheme() != "https" => return Err(TransportError::InvalidTarget),
        "remote" => {}
        _ => return Err(TransportError::InvalidTarget),
    }
    Ok(parsed.to_string().trim_end_matches('/').to_owned())
}

pub(crate) async fn validate_call_target(
    call: &ProviderCall,
) -> Result<Option<Vec<SocketAddr>>, TransportError> {
    if call.connection_kind == "remote" && !call.remote_confirmed {
        return Err(TransportError::InvalidTarget);
    }
    let normalized = normalize_base_url(&call.base_url, &call.connection_kind)?;
    if call.connection_kind == "local" {
        return Ok(None);
    }
    let parsed = Url::parse(&normalized).map_err(|_| TransportError::InvalidTarget)?;
    let host = match parsed.host().ok_or(TransportError::InvalidTarget)? {
        url::Host::Ipv4(address) => return check_literal_address(address.into()),
        url::Host::Ipv6(address) => return check_literal_address(address.into()),
        url::Host::Domain(host) => host,
    };
    let port = parsed
        .port_or_known_default()
        .ok_or(TransportError::InvalidTarget)?;
    let addresses = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::net::lookup_host((host, port)),
    )
    .await
    .map_err(|_| TransportError::Timeout)?
    .map_err(|_| TransportError::Network)?;
    let mut resolved_addresses = Vec::new();
    for address in addresses {
        if !is_public_address(address.ip()) {
            return Err(TransportError::ProhibitedAddress);
        }
        resolved_addresses.push(address);
    }
    if resolved_addresses.is_empty() {
        return Err(TransportError::Network);
    }
    Ok(Some(resolved_addresses))
}

fn check_literal_address(address: IpAddr) -> Result<Option<Vec<SocketAddr>>, TransportError> {
    if is_public_address(address) {
        Ok(None)
    } else {
        Err(TransportError::ProhibitedAddress)
    }
}

pub(crate) fn provider_http_client_builder() -> ClientBuilder {
    // Running generations have no total request deadline and can be cancelled by their run.
    Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
}

async fn client_for_call(client: &Client, call: &ProviderCall) -> Result<Client, TransportError> {
    let Some(addresses) = validate_call_target(call).await? else {
        return Ok(client.clone());
    };
    let host = Url::parse(&call.base_url)
        .map_err(|_| TransportError::InvalidTarget)?
        .host_str()
        .ok_or(TransportError::InvalidTarget)?
        .to_owned();
    provider_http_client_builder()
        .resolve_to_addrs(&host, &addresses)
        .build()
        .map_err(|_| TransportError::Network)
}

fn is_public_address(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => {
            let octets = address.octets();
            !address.is_private()
                && !address.is_loopback()
                && !address.is_link_local()
                && !address.is_unspecified()
                && !address.is_broadcast()
                && !address.is_multicast()
                && octets[0] != 0
                && octets[0] < 240
                && !(octets[0] == 100 && (64..=127).contains(&octets[1]))
                && !(octets[0] == 192 && octets[1] == 0)
                && !(octets[0] == 198 && (octets[1] == 18 || octets[1] == 19))
                && !(octets[0] == 198 && octets[1] == 51 && octets[2] == 100)
                && !(octets[0] == 203 && octets[1] == 0 && octets[2] == 113)
        }
        IpAddr::V6(address) => {
            let segments = address.segments();
            !address.is_loopback()
                && !address.is_unspecified()
                && !address.is_multicast()
                && !address.is_unique_local()
                && !address.is_unicast_link_local()
                && segments[0] & 0xe000 == 0x2000
                && !(segments[0] == 0x2001 && segments[1] == 0x0db8)
                && segments[0] != 0x2002
                && address
                    .to_ipv4_mapped()
                    .is_none_or(|mapped| is_public_address(IpAddr::V4(mapped)))
        }
    }
}

pub(crate) async fn list_models(
    client: &Client,
    call: &ProviderCall,
    credential: Option<&str>,
    cancellation: &CancellationToken,
) -> Result<Vec<CatalogCandidate>, TransportError> {
    let client = tokio::select! {
        _ = cancellation.cancelled() => return Err(TransportError::Cancelled),
        client = client_for_call(client, call) => client?,
    };
    let mut cursor: Option<String> = None;
    let mut seen_cursors = HashSet::new();
    let mut seen_models = HashSet::new();
    let mut models = Vec::new();
    for _ in 0..MAX_CATALOG_PAGES {
        let url = catalog_url(call, cursor.as_deref())?;
        let request = authorized_request(&client, call, credential, Method::GET, url, None)?
            .timeout(PROVIDER_CHECK_TIMEOUT);
        let response = tokio::select! {
            _ = cancellation.cancelled() => return Err(TransportError::Cancelled),
            response = request.send() => response.map_err(map_network_error)?,
        };
        let body = read_json_response(response, cancellation).await?;
        let (page, next_cursor) = parse_catalog_page(&call.protocol, body)?;
        models.extend(
            page.into_iter()
                .filter(|model| seen_models.insert(model.upstream_id.clone())),
        );
        if models.len() > MAX_CATALOG_MODELS {
            return Err(TransportError::ResponseTooLarge);
        }
        match next_cursor {
            Some(next) if !next.is_empty() && seen_cursors.insert(next.clone()) => {
                cursor = Some(next);
            }
            Some(_) => return Err(TransportError::InvalidResponse),
            None => return Ok(models),
        }
    }
    Err(TransportError::ResponseTooLarge)
}

pub(crate) async fn send_chat_probe(
    client: &Client,
    call: &ProviderCall,
    credential: Option<&str>,
    input: &ChatInput,
    cancellation: &CancellationToken,
) -> Result<Response, TransportError> {
    let (client, mut request) = prepare_chat(client, call, credential, input, cancellation).await?;
    *request.timeout_mut() = Some(PROVIDER_CHECK_TIMEOUT);
    let response = send_prepared_chat((client, request), cancellation).await?;
    if !response.status().is_success() {
        return Err(TransportError::HttpStatus(response.status().as_u16()));
    }
    Ok(response)
}

pub(crate) async fn prepare_chat(
    client: &Client,
    call: &ProviderCall,
    credential: Option<&str>,
    input: &ChatInput,
    cancellation: &CancellationToken,
) -> Result<(Client, Request), TransportError> {
    let client = tokio::select! {
        _ = cancellation.cancelled() => return Err(TransportError::Cancelled),
        client = client_for_call(client, call) => client?,
    };
    let (method, url, body) = chat_request(call, input)?;
    let request = authorized_request(&client, call, credential, method, url, Some(body))?
        .build()
        .map_err(map_network_error)?;
    Ok((client, request))
}

pub(crate) async fn send_prepared_chat(
    (client, request): (Client, Request),
    cancellation: &CancellationToken,
) -> Result<Response, TransportError> {
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(TransportError::Cancelled),
        response = client.execute(request) => response.map_err(map_network_error),
    }
}

pub(crate) struct StreamDecoder {
    protocol: String,
    buffer: Vec<u8>,
    complete: bool,
    finish_reason: Option<&'static str>,
    has_text: bool,
    frame_error: Option<TransportError>,
    usage: RunUsage,
    output_bytes: usize,
    stream_bytes: usize,
    leading_tag: reasoning::LeadingThinkTag,
    anthropic_blocks: std::collections::HashMap<u64, bool>,
}

impl StreamDecoder {
    pub(crate) fn new(protocol: &str, options: ReasoningOptions) -> Self {
        Self {
            protocol: protocol.to_owned(),
            buffer: Vec::new(),
            complete: false,
            finish_reason: None,
            has_text: false,
            frame_error: None,
            usage: RunUsage::default(),
            output_bytes: 0,
            stream_bytes: 0,
            leading_tag: options.leading_tag(),
            anthropic_blocks: Default::default(),
        }
    }

    pub(crate) fn push(&mut self, bytes: &[u8]) -> Vec<OutputFragment> {
        let mut deltas = Vec::new();
        if self.frame_error.is_some() {
            return deltas;
        }
        let remaining = MAX_STREAM_BYTES.saturating_sub(self.stream_bytes);
        let overflow = bytes.len() > remaining;
        let bytes = &bytes[..bytes.len().min(remaining)];
        self.stream_bytes += bytes.len();
        self.buffer.extend_from_slice(bytes);
        let mut consumed = 0;
        while let Some((length, delimiter)) =
            frame_boundary(&self.buffer[consumed..], &self.protocol)
        {
            let frame = self.buffer[consumed..consumed + length].to_vec();
            consumed += length + delimiter;
            self.consume_frame(&frame, &mut deltas);
            if self.frame_error.is_some() {
                break;
            }
        }
        self.buffer.drain(..consumed);
        if overflow || self.buffer.len() > MAX_FRAME_BYTES {
            self.frame_error
                .get_or_insert(TransportError::ResponseTooLarge);
        }
        deltas
    }

    fn consume_frame(&mut self, frame: &[u8], deltas: &mut Vec<OutputFragment>) {
        if frame.len() > MAX_FRAME_BYTES {
            self.frame_error = Some(TransportError::ResponseTooLarge);
            return;
        }
        let previous = deltas.len();
        let error = self.decode_frame(frame, deltas).err();
        self.check_output_limit(deltas, previous);
        if let Some(error) = error {
            self.frame_error.get_or_insert(error);
        }
    }

    fn check_output_limit(&mut self, deltas: &mut Vec<OutputFragment>, start: usize) {
        for (offset, delta) in deltas[start..].iter().enumerate() {
            if let OutputFragment::Answer(text) = delta {
                if self.output_bytes + text.len() > MAX_OUTPUT_BYTES {
                    self.frame_error = Some(TransportError::ResponseTooLarge);
                    deltas.truncate(start + offset);
                    return;
                }
                self.output_bytes += text.len();
                self.has_text |= !text.trim().is_empty();
            }
        }
    }

    pub(crate) fn has_frame_error(&self) -> bool {
        self.frame_error.is_some()
    }

    pub(crate) fn take_frame_error(&mut self) -> Option<TransportError> {
        self.frame_error.take()
    }

    pub(crate) fn usage(&self) -> Option<RunUsage> {
        (self.usage != RunUsage::default()).then(|| self.usage.clone())
    }

    pub(crate) fn finish(&mut self) -> (Vec<OutputFragment>, Result<&'static str, TransportError>) {
        let mut deltas = Vec::new();
        if self.frame_error.is_none() && self.protocol == "ollama_chat" && !self.buffer.is_empty() {
            let frame = std::mem::take(&mut self.buffer);
            self.consume_frame(&frame, &mut deltas);
        }
        let previous = deltas.len();
        self.leading_tag.finish(&mut deltas);
        self.check_output_limit(&mut deltas, previous);
        let result = match (self.take_frame_error(), self.complete, self.finish_reason) {
            (Some(error), _, _) => Err(error),
            (None, true, Some(reason)) if self.has_text => Ok(reason),
            (None, true, Some(_)) => Err(TransportError::EmptyResponse),
            _ => Err(TransportError::Truncated),
        };
        (deltas, result)
    }

    fn decode_frame(
        &mut self,
        frame: &[u8],
        output: &mut Vec<OutputFragment>,
    ) -> Result<(), TransportError> {
        let frame = std::str::from_utf8(frame).map_err(|_| TransportError::InvalidResponse)?;
        let frame = frame.trim_matches(['\r', '\n']);
        if frame.is_empty() || self.complete {
            return Ok(());
        }
        if self.protocol == "ollama_chat" {
            let value: Value =
                serde_json::from_str(frame).map_err(|_| TransportError::InvalidResponse)?;
            if let Some(error) = value.get("error") {
                if !error.is_null() {
                    return Err(TransportError::Upstream);
                }
            }
            if value.get("done").and_then(Value::as_bool) == Some(true) {
                self.usage.input_tokens = value.get("prompt_eval_count").and_then(Value::as_u64);
                self.usage.output_tokens = value.get("eval_count").and_then(Value::as_u64);
                self.finish_reason = Some(match value.get("done_reason").and_then(Value::as_str) {
                    Some("length") => "length",
                    Some("stop") | None => "stop",
                    _ => return Err(TransportError::InvalidResponse),
                });
                self.complete = true;
            }
            push_reasoning(
                output,
                anychat_core::ReasoningKind::Thinking,
                value.pointer("/message/thinking"),
            );
            push_answer(output, value.pointer("/message/content"));
            return Ok(());
        }

        let normalized = frame.replace("\r\n", "\n");
        let mut event_name = String::new();
        let mut data_lines = Vec::new();
        for line in normalized.lines() {
            if let Some(value) = line.strip_prefix("event:") {
                event_name = value.trim().to_owned();
            } else if let Some(value) = line.strip_prefix("data:") {
                data_lines.push(value.strip_prefix(' ').unwrap_or(value));
            }
        }
        let data = data_lines.join("\n");
        if data.is_empty() {
            return Ok(());
        }
        if data == "[DONE]" && self.protocol == "openai_chat_completions" {
            self.complete = true;
            return Ok(());
        }
        let value: Value =
            serde_json::from_str(&data).map_err(|_| TransportError::InvalidResponse)?;
        if event_name == "error"
            || value.get("type").and_then(Value::as_str) == Some("error")
            || value.get("error").is_some_and(|error| !error.is_null())
        {
            return Err(TransportError::Upstream);
        }
        let event_type = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or(&event_name);
        self.capture_usage(&value);
        match self.protocol.as_str() {
            "openai_chat_completions" => {
                let thought = value.pointer("/choices/0/delta/reasoning_content");
                if thought
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.is_empty())
                {
                    self.leading_tag.prefer_structured(output);
                    push_reasoning(output, anychat_core::ReasoningKind::Thinking, thought);
                }
                if let Some(delta) = value
                    .pointer("/choices/0/delta/content")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        value
                            .pointer("/choices/0/delta/refusal")
                            .and_then(Value::as_str)
                    })
                {
                    self.leading_tag.push(delta, output);
                }
                if let Some(reason) = value
                    .pointer("/choices/0/finish_reason")
                    .and_then(Value::as_str)
                {
                    self.finish_reason = Some(match reason {
                        "stop" => "stop",
                        "length" => "length",
                        "content_filter" => return Err(TransportError::Filtered),
                        "tool_calls" | "function_call" => {
                            return Err(TransportError::UnsupportedContent)
                        }
                        _ => return Err(TransportError::InvalidResponse),
                    });
                }
            }
            "openai_responses" => {
                match event_type {
                    "response.completed" => {
                        if value.pointer("/response/status").and_then(Value::as_str)
                            != Some("completed")
                        {
                            return Err(TransportError::InvalidResponse);
                        }
                        self.complete = true;
                        self.finish_reason = Some("stop");
                    }
                    "response.incomplete" => {
                        self.finish_reason = Some(
                            match value
                                .pointer("/response/incomplete_details/reason")
                                .and_then(Value::as_str)
                            {
                                Some("max_output_tokens") => "length",
                                Some("content_filter") => return Err(TransportError::Filtered),
                                _ => return Err(TransportError::Truncated),
                            },
                        );
                        self.complete = true;
                    }
                    "response.failed" => return Err(TransportError::Upstream),
                    "response.output_item.added" | "response.output_item.done"
                        if value
                            .pointer("/item/type")
                            .and_then(Value::as_str)
                            .is_some_and(|kind| !matches!(kind, "message" | "reasoning")) =>
                    {
                        return Err(TransportError::UnsupportedContent);
                    }
                    _ => {}
                }
                match event_type {
                    "response.output_text.delta" | "response.refusal.delta" => {
                        let delta = value
                            .get("delta")
                            .and_then(Value::as_str)
                            .ok_or(TransportError::InvalidResponse)?;
                        output.push(OutputFragment::Answer(delta.to_owned()));
                    }
                    "response.reasoning_summary_text.delta" => {
                        push_reasoning(
                            output,
                            anychat_core::ReasoningKind::Summary,
                            value.get("delta"),
                        );
                    }
                    _ => {}
                }
            }
            "anthropic_messages" => {
                if event_type == "message_stop" {
                    self.complete = true;
                }
                if event_type == "message_delta" {
                    self.finish_reason = Some(
                        match value.pointer("/delta/stop_reason").and_then(Value::as_str) {
                            Some("end_turn" | "stop_sequence") => "stop",
                            Some("max_tokens" | "model_context_window_exceeded") => "length",
                            Some("refusal") => return Err(TransportError::Filtered),
                            Some("tool_use" | "pause_turn") => {
                                return Err(TransportError::UnsupportedContent)
                            }
                            _ => return Err(TransportError::InvalidResponse),
                        },
                    );
                }
                let index = value.get("index").and_then(Value::as_u64);
                match event_type {
                    "content_block_start" => {
                        match value.pointer("/content_block/type").and_then(Value::as_str) {
                            Some("tool_use") => return Err(TransportError::UnsupportedContent),
                            Some("thinking") => {
                                if let Some(index) = index {
                                    self.anthropic_blocks.insert(index, true);
                                }
                                push_reasoning(
                                    output,
                                    anychat_core::ReasoningKind::Summary,
                                    value.pointer("/content_block/thinking"),
                                );
                            }
                            Some("text") => {
                                if let Some(index) = index {
                                    self.anthropic_blocks.insert(index, false);
                                }
                                push_answer(output, value.pointer("/content_block/text"));
                            }
                            _ => {}
                        }
                    }
                    "content_block_delta" => {
                        let block = index
                            .and_then(|index| self.anthropic_blocks.get(&index))
                            .copied();
                        match value.pointer("/delta/type").and_then(Value::as_str) {
                            Some("thinking_delta") if block != Some(false) => {
                                push_reasoning(
                                    output,
                                    anychat_core::ReasoningKind::Summary,
                                    value.pointer("/delta/thinking"),
                                );
                            }
                            Some("text_delta") | None if block != Some(true) => {
                                push_answer(output, value.pointer("/delta/text"));
                            }
                            _ => {}
                        }
                    }
                    "content_block_stop" => {
                        if let Some(index) = index {
                            self.anthropic_blocks.remove(&index);
                        }
                    }
                    _ => {}
                }
            }
            "gemini_generate_content" => {
                let candidates = value.get("candidates").and_then(Value::as_array);
                if let Some(candidates) = candidates {
                    if let Some(candidate) = candidates.first() {
                        if let Some(parts) = candidate
                            .pointer("/content/parts")
                            .and_then(Value::as_array)
                        {
                            for part in parts {
                                if part.get("functionCall").is_some() {
                                    return Err(TransportError::UnsupportedContent);
                                }
                                if part.get("thought").and_then(Value::as_bool) == Some(true) {
                                    push_reasoning(
                                        output,
                                        anychat_core::ReasoningKind::Summary,
                                        part.get("text"),
                                    );
                                } else {
                                    push_answer(output, part.get("text"));
                                }
                            }
                        }
                        if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str)
                        {
                            self.finish_reason = Some(match reason {
                                "STOP" => "stop",
                                "MAX_TOKENS" => "length",
                                "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT"
                                | "SPII" => return Err(TransportError::Filtered),
                                "MALFORMED_FUNCTION_CALL" | "UNEXPECTED_TOOL_CALL" => {
                                    return Err(TransportError::UnsupportedContent)
                                }
                                _ => return Err(TransportError::InvalidResponse),
                            });
                            self.complete = true;
                        }
                    }
                }
                if value.pointer("/promptFeedback/blockReason").is_some() {
                    return Err(TransportError::Filtered);
                }
            }
            _ => return Err(TransportError::InvalidResponse),
        };
        Ok(())
    }

    fn capture_usage(&mut self, value: &Value) {
        let (input, output, total, cached_input, reasoning) = match self.protocol.as_str() {
            "openai_chat_completions" => (
                "/usage/prompt_tokens",
                "/usage/completion_tokens",
                "/usage/total_tokens",
                "/usage/prompt_tokens_details/cached_tokens",
                "/usage/completion_tokens_details/reasoning_tokens",
            ),
            "openai_responses" => (
                "/response/usage/input_tokens",
                "/response/usage/output_tokens",
                "/response/usage/total_tokens",
                "/response/usage/input_tokens_details/cached_tokens",
                "/response/usage/output_tokens_details/reasoning_tokens",
            ),
            "anthropic_messages" => (
                "/message/usage/input_tokens",
                "/usage/output_tokens",
                "",
                "/message/usage/cache_read_input_tokens",
                "",
            ),
            "gemini_generate_content" => (
                "/usageMetadata/promptTokenCount",
                "/usageMetadata/candidatesTokenCount",
                "/usageMetadata/totalTokenCount",
                "/usageMetadata/cachedContentTokenCount",
                "/usageMetadata/thoughtsTokenCount",
            ),
            _ => return,
        };
        let number = |path| value.pointer(path).and_then(Value::as_u64);
        let usage = &mut self.usage;
        usage.input_tokens = number(input).or(usage.input_tokens);
        usage.output_tokens = number(output).or(usage.output_tokens);
        usage.total_tokens = number(total).or(usage.total_tokens);
        usage.cached_input_tokens = number(cached_input).or(usage.cached_input_tokens);
        usage.reasoning_tokens = number(reasoning).or(usage.reasoning_tokens);
    }
}

fn push_answer(output: &mut Vec<OutputFragment>, value: Option<&Value>) {
    if let Some(text) = value
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
    {
        output.push(OutputFragment::Answer(text.to_owned()));
    }
}

fn push_reasoning(
    output: &mut Vec<OutputFragment>,
    kind: anychat_core::ReasoningKind,
    value: Option<&Value>,
) {
    if let Some(text) = value
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
    {
        output.push(OutputFragment::Reasoning(kind, text.to_owned()));
    }
}

fn frame_boundary(buffer: &[u8], protocol: &str) -> Option<(usize, usize)> {
    if protocol == "ollama_chat" {
        return buffer
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|index| (index, 1));
    }
    let mut index = 0;
    while index + 1 < buffer.len() {
        if buffer[index] == b'\n' && buffer[index + 1] == b'\n' {
            return Some((index, 2));
        }
        if buffer[index..].starts_with(b"\r\n\r\n") {
            return Some((index, 4));
        }
        index += 1;
    }
    None
}

fn chat_request(
    call: &ProviderCall,
    input: &ChatInput,
) -> Result<(Method, Url, Value), TransportError> {
    let base = Url::parse(&call.base_url).map_err(|_| TransportError::InvalidTarget)?;
    let system = &input.system_prompt;
    let max_output_tokens = input.max_output_tokens;
    let messages = || {
        input
            .messages()
            .map(|(role, text)| json!({"role":role,"content":text}))
            .collect::<Vec<_>>()
    };
    let messages_with_system = || {
        let mut values = messages();
        if !system.is_empty() {
            values.insert(0, json!({"role":"system","content":system}));
        }
        values
    };
    let reasoning = ReasoningOptions::parse(&call.protocol, &call.compat_options)
        .ok_or(TransportError::InvalidTarget)?;
    let (endpoint, mut body) = match call.protocol.as_str() {
        "openai_chat_completions" => {
            let mut body = json!({"model":call.upstream_model_id,"messages":messages_with_system(),"stream":true});
            if let Some(limit) = max_output_tokens {
                let output_field = call
                    .compat_options
                    .get("maxTokensField")
                    .and_then(Value::as_str)
                    .unwrap_or("max_completion_tokens");
                body[output_field] = json!(limit);
            }
            if let Some(effort) = call
                .compat_options
                .get("reasoningEffort")
                .and_then(Value::as_str)
            {
                body["reasoning_effort"] = json!(effort);
            }
            if call
                .compat_options
                .get("includeUsage")
                .and_then(Value::as_bool)
                == Some(true)
            {
                body["stream_options"] = json!({"include_usage":true});
            }
            ("chat/completions", body)
        }
        "openai_responses" => {
            let items: Vec<_> = input
                .messages()
                .map(|(role, text)| json!({"role":role,"type":"message","content":text}))
                .collect();
            let mut body =
                json!({"model":call.upstream_model_id,"input":items,"stream":true,"store":false});
            if let Some(limit) = max_output_tokens {
                body["max_output_tokens"] = json!(limit);
            }
            if !system.is_empty() {
                body["instructions"] = json!(system);
            }
            ("responses", body)
        }
        "anthropic_messages" => {
            let limit = max_output_tokens.unwrap_or(anychat_core::DEFAULT_OUTPUT_TOKENS);
            let mut body = json!({"model":call.upstream_model_id,"max_tokens":limit,"messages":messages(),"stream":true});
            if !system.is_empty() {
                body["system"] = json!(system);
            }
            ("messages", body)
        }
        "gemini_generate_content" => {
            let model = normalize_gemini_model_id(&call.upstream_model_id)?;
            let endpoint = format!("models/{model}:streamGenerateContent");
            let mut url = append_path(base, &endpoint)?;
            url.query_pairs_mut().append_pair("alt", "sse");
            let contents: Vec<_> = input.messages().map(|(role, text)| json!({"role":if role == "assistant" {"model"} else {role},"parts":[{"text":text}]})).collect();
            let mut body = json!({"contents":contents});
            if let Some(limit) = max_output_tokens {
                body["generationConfig"]["maxOutputTokens"] = json!(limit);
            }
            if let Some(temperature) = input.temperature {
                body["generationConfig"]["temperature"] = json!(temperature);
            }
            if !system.is_empty() {
                body["systemInstruction"] = json!({"parts":[{"text":system}]});
            }
            reasoning.apply(&mut body);
            return Ok((Method::POST, url, body));
        }
        "ollama_chat" => {
            let mut body = json!({"model":call.upstream_model_id,"messages":messages_with_system(),"stream":true});
            if let Some(limit) = max_output_tokens {
                body["options"]["num_predict"] = json!(limit);
            }
            if let Some(temperature) = input.temperature {
                body["options"]["temperature"] = json!(temperature);
            }
            ("chat", body)
        }
        _ => return Err(TransportError::InvalidTarget),
    };
    reasoning.apply(&mut body);
    Ok((Method::POST, append_path(base, endpoint)?, body))
}

pub(crate) fn normalize_gemini_model_id(model_id: &str) -> Result<String, TransportError> {
    let model_id = model_id.strip_prefix("models/").unwrap_or(model_id);
    if model_id.is_empty()
        || model_id.contains('/')
        || model_id == "."
        || model_id == ".."
        || !model_id.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
        })
    {
        return Err(TransportError::InvalidTarget);
    }
    Ok(model_id.to_owned())
}

fn append_path(mut base: Url, operation: &str) -> Result<Url, TransportError> {
    let operation = operation.trim_start_matches('/');
    let mut segments = base
        .path_segments_mut()
        .map_err(|_| TransportError::InvalidTarget)?;
    segments.pop_if_empty();
    for segment in operation.split('/') {
        segments.push(segment);
    }
    drop(segments);
    Ok(base)
}

fn catalog_url(call: &ProviderCall, cursor: Option<&str>) -> Result<Url, TransportError> {
    let base = Url::parse(&call.base_url).map_err(|_| TransportError::InvalidTarget)?;
    match call.protocol.as_str() {
        "ollama_chat" => append_path(base, "tags"),
        "openai_chat_completions" | "openai_responses" => {
            let mut url = append_path(base, "models")?;
            if let Some(cursor) = cursor {
                url.query_pairs_mut().append_pair("after", cursor);
            }
            Ok(url)
        }
        "anthropic_messages" => {
            let mut url = append_path(base, "models")?;
            if let Some(cursor) = cursor {
                url.query_pairs_mut().append_pair("after_id", cursor);
            }
            Ok(url)
        }
        "gemini_generate_content" => {
            let mut url = append_path(base, "models")?;
            if let Some(cursor) = cursor {
                url.query_pairs_mut().append_pair("pageToken", cursor);
            }
            Ok(url)
        }
        _ => Err(TransportError::InvalidTarget),
    }
}

fn authorized_request(
    client: &Client,
    call: &ProviderCall,
    credential: Option<&str>,
    method: Method,
    url: Url,
    body: Option<Value>,
) -> Result<RequestBuilder, TransportError> {
    let mut request = client.request(method, url).header(
        header::ACCEPT,
        if call.protocol == "ollama_chat" && body.is_some() {
            "application/x-ndjson"
        } else if body.is_some() {
            "text/event-stream"
        } else {
            "application/json"
        },
    );
    if let Some(body) = body {
        request = request.json(&body);
    }
    match call.auth_kind.as_str() {
        "none" => {}
        "bearer" => {
            let credential = credential.ok_or(TransportError::MissingCredential)?;
            request = request.bearer_auth(credential);
            if call.protocol == "anthropic_messages" {
                request = request.header("anthropic-version", "2026-10-21");
            }
        }
        "anthropic_api_key" => {
            let credential = credential.ok_or(TransportError::MissingCredential)?;
            request = request
                .header("x-api-key", credential)
                .header("anthropic-version", "2023-06-01");
        }
        "gemini_api_key" => {
            let credential = credential.ok_or(TransportError::MissingCredential)?;
            request = request.header("x-goog-api-key", credential);
        }
        _ => return Err(TransportError::InvalidTarget),
    }
    Ok(request)
}

async fn read_json_response(
    mut response: Response,
    cancellation: &CancellationToken,
) -> Result<Value, TransportError> {
    if !response.status().is_success() {
        return Err(TransportError::HttpStatus(response.status().as_u16()));
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_JSON_BYTES as u64)
    {
        return Err(TransportError::ResponseTooLarge);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = tokio::select! {
        _ = cancellation.cancelled() => return Err(TransportError::Cancelled),
        chunk = response.chunk() => chunk.map_err(map_network_error)?,
    } {
        if bytes.len() + chunk.len() > MAX_JSON_BYTES {
            return Err(TransportError::ResponseTooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| TransportError::InvalidResponse)
}

#[derive(Debug, Deserialize)]
struct CatalogPage {
    data: Option<Vec<Value>>,
    models: Option<Vec<Value>>,
    #[serde(default)]
    has_more: bool,
    next_page: Option<String>,
    #[serde(rename = "nextPageToken")]
    next_page_token: Option<String>,
}

fn parse_catalog_page(
    protocol: &str,
    value: Value,
) -> Result<(Vec<CatalogCandidate>, Option<String>), TransportError> {
    let page: CatalogPage =
        serde_json::from_value(value).map_err(|_| TransportError::InvalidResponse)?;
    let raw_items = if protocol == "gemini_generate_content" || protocol == "ollama_chat" {
        page.models
    } else {
        page.data
    }
    .ok_or(TransportError::InvalidResponse)?;
    let cursor = match protocol {
        "openai_chat_completions" | "openai_responses" | "anthropic_messages" if page.has_more => {
            let last_id = raw_items
                .last()
                .and_then(|item| item.get("id"))
                .and_then(Value::as_str)
                .ok_or(TransportError::InvalidResponse)?;
            Some(last_id.to_owned())
        }
        "gemini_generate_content" => page.next_page_token,
        _ => page.next_page,
    };
    let mut items = Vec::new();
    for item in raw_items {
        let raw_id = item
            .get("id")
            .or_else(|| item.get("name"))
            .or_else(|| item.get("model"))
            .and_then(Value::as_str);
        let Some(raw_id) = raw_id else { continue };
        let upstream_id = if protocol == "gemini_generate_content" {
            normalize_gemini_model_id(raw_id)?
        } else {
            raw_id.to_owned()
        };
        if upstream_id.is_empty() || upstream_id.len() > 512 {
            continue;
        }
        let display_name = item
            .get("display_name")
            .or_else(|| item.get("displayName"))
            .and_then(Value::as_str)
            .unwrap_or(&upstream_id)
            .to_owned();
        let mut capabilities = serde_json::Map::new();
        if let Some(methods) = item.get("supportedGenerationMethods") {
            capabilities.insert("supportedGenerationMethods".into(), methods.clone());
        }
        if let Some(limit) = item.get("inputTokenLimit") {
            capabilities.insert("inputTokenLimit".into(), limit.clone());
        }
        if let Some(limit) = item.get("outputTokenLimit") {
            capabilities.insert("outputTokenLimit".into(), limit.clone());
        }
        items.push(CatalogCandidate {
            upstream_id,
            display_name,
            capabilities: Value::Object(capabilities),
        });
    }
    Ok((items, cursor))
}

fn map_network_error(error: reqwest::Error) -> TransportError {
    if error.is_timeout() {
        TransportError::Timeout
    } else {
        TransportError::Network
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn generation_transport_keeps_reading_after_five_minutes() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;
        use tokio::time::{advance, pause, resume};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = provider_http_client_builder().build().unwrap();
        let request = client
            .get(format!("http://{}/chat", listener.local_addr().unwrap()))
            .build()
            .unwrap();
        let response = tokio::spawn(async move {
            send_prepared_chat((client, request), &CancellationToken::new()).await
        });

        let (mut socket, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(&mut socket);
        let mut line = String::new();
        loop {
            assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            line.clear();
        }
        pause();
        advance(PROVIDER_CHECK_TIMEOUT + Duration::from_secs(1)).await;
        resume();

        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\nhello ")
            .await
            .unwrap();
        let mut response = response.await.unwrap().unwrap();
        assert_eq!(response.chunk().await.unwrap().unwrap(), "hello ");

        pause();
        advance(PROVIDER_CHECK_TIMEOUT + Duration::from_secs(1)).await;
        resume();

        socket.write_all(b"world").await.unwrap();
        assert_eq!(response.bytes().await.unwrap(), "world");
    }

    #[test]
    fn native_thinking_is_kept_separate_from_answers_for_each_protocol() {
        use anychat_core::ReasoningKind::{Summary, Thinking};
        let examples = [
            (
                "openai_chat_completions",
                r#"{"choices":[{"delta":{"reasoning_content":"thought","content":"answer"}}]}"#,
                Thinking,
            ),
            (
                "openai_responses",
                r#"{"type":"response.reasoning_summary_text.delta","item_id":"rs_1","summary_index":0,"delta":"thought"}
{"type":"response.reasoning_summary_text.done","item_id":"rs_1","summary_index":0,"text":"thought"}
{"type":"response.output_text.delta","delta":"answer"}"#,
                Summary,
            ),
            (
                "anthropic_messages",
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"thought"}}
{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"opaque"}}
{"type":"content_block_stop","index":0}
{"type":"content_block_start","index":1,"content_block":{"type":"text","text":"answer"}}"#,
                Summary,
            ),
            (
                "gemini_generate_content",
                r#"{"candidates":[{"content":{"parts":[{"text":"thought","thought":true},{"thoughtSignature":"opaque"},{"text":"answer"}]}}]}"#,
                Summary,
            ),
            (
                "ollama_chat",
                r#"{"message":{"thinking":"thought","content":"answer"},"done":false}"#,
                Thinking,
            ),
        ];
        for (protocol, frames, kind) in examples {
            let wire = frames
                .lines()
                .map(|frame| {
                    if protocol == "ollama_chat" {
                        format!("{frame}\n")
                    } else {
                        format!("data: {frame}\n\n")
                    }
                })
                .collect::<String>();
            let mut decoder = StreamDecoder::new(protocol, ReasoningOptions::default());
            let parts: Vec<_> = wire
                .as_bytes()
                .chunks(3)
                .flat_map(|chunk| decoder.push(chunk))
                .collect();
            assert!(decoder.take_frame_error().is_none(), "{protocol}");
            assert_eq!(
                parts,
                vec![
                    OutputFragment::Reasoning(kind, "thought".into()),
                    OutputFragment::Answer("answer".into()),
                ],
                "{protocol}"
            );
        }
    }

    #[test]
    fn leading_think_extension_preserves_split_markers_and_reports_only_thinking_as_empty() {
        let protocol = "openai_chat_completions";
        let options = ReasoningOptions::parse(
            protocol,
            &json!({"reasoning":{"decode":"leading_think_tag"}}),
        )
        .unwrap();
        let mut decoder = StreamDecoder::new(protocol, options);
        let mut fragments = Vec::new();
        for content in [" <thi", "nk>分析</th", "ink>答", "<think>正文"] {
            let value = json!({"choices":[{"delta":{"content":content}}]});
            fragments.extend(decoder.push(format!("data: {value}\n\n").as_bytes()));
        }
        assert_eq!(
            fragments,
            vec![
                OutputFragment::Reasoning(anychat_core::ReasoningKind::Thinking, "分析".into()),
                OutputFragment::ReasoningEnded,
                OutputFragment::Answer("答".into()),
                OutputFragment::Answer("<think>正文".into()),
            ]
        );

        let mut decoder = StreamDecoder::new("ollama_chat", ReasoningOptions::default());
        decoder.push(b"{\"message\":{\"thinking\":\"thought\"},\"done\":true}");
        let (fragments, result) = decoder.finish();
        assert_eq!(
            fragments,
            vec![OutputFragment::Reasoning(
                anychat_core::ReasoningKind::Thinking,
                "thought".into()
            )]
        );
        assert!(matches!(result, Err(TransportError::EmptyResponse)));
    }

    #[test]
    fn thinking_budget_and_request_options_are_scoped_to_their_protocol() {
        let options = json!({"reasoning":{"request":"budget","budgetTokens":2048}});
        assert!(ReasoningOptions::parse("ollama_chat", &options).is_none());
        let options = ReasoningOptions::parse("anthropic_messages", &options).unwrap();
        let limits = ModelTokenLimits {
            output: Some(2500),
            ..Default::default()
        };
        assert_eq!(options.output_limit(None, limits).unwrap(), Some(2500));
        assert!(options.output_limit(Some(2048), limits).is_err());
        assert!(options.output_limit(Some(2501), limits).is_err());
        let mut body = json!({});
        options.apply(&mut body);
        assert_eq!(
            body["thinking"],
            json!({"type":"enabled","budget_tokens":2048})
        );
    }

    fn answer_deltas(
        decoder: &mut StreamDecoder,
        bytes: &[u8],
    ) -> Result<Vec<String>, TransportError> {
        let deltas = decoder.push(bytes);
        if deltas.is_empty() {
            if let Some(error) = decoder.take_frame_error() {
                return Err(error);
            }
        }
        Ok(deltas
            .into_iter()
            .filter_map(|fragment| match fragment {
                OutputFragment::Answer(text) => Some(text),
                _ => None,
            })
            .collect())
    }

    #[test]
    fn local_http_accepts_literal_loopback_and_private_ips() {
        for host in [
            "127.0.0.1",
            "10.0.0.5",
            "172.16.0.1",
            "192.168.10.101",
            "[::1]",
            "[fd00::1]",
        ] {
            let endpoint = format!("http://{host}:8080/gateway/v1");
            assert_eq!(
                normalize_base_url(&format!("{endpoint}/"), "local").unwrap(),
                endpoint
            );
            assert!(normalize_base_url(&endpoint, "remote").is_err());
        }
        for host in [
            "localhost",
            "model.lan",
            "172.32.0.1",
            "8.8.8.8",
            "169.254.169.254",
            "0.0.0.0",
            "[fe80::1]",
        ] {
            assert!(
                normalize_base_url(&format!("http://{host}/v1"), "local").is_err(),
                "{host}"
            );
        }
        assert!(normalize_base_url("https://provider.example/v1", "remote").is_ok());
        assert!(normalize_base_url("http://provider.example/v1", "remote").is_err());
    }

    #[test]
    fn gemini_model_ids_have_one_canonical_resource_segment() {
        assert_eq!(
            normalize_gemini_model_id("models/gemini-2.5-flash").unwrap(),
            "gemini-2.5-flash"
        );
        assert!(normalize_gemini_model_id("models/team/model").is_err());
    }

    #[test]
    fn chat_stream_decoder_handles_split_utf8_frames_and_terminal_marker() {
        let mut decoder =
            StreamDecoder::new("openai_chat_completions", ReasoningOptions::default());
        let frame = "data: {\"choices\":[{\"delta\":{\"content\":\"你好\"}}]}\n\n";
        let bytes = frame.as_bytes();
        let split = bytes.iter().position(|byte| *byte >= 0x80).unwrap() + 1;
        assert!(answer_deltas(&mut decoder, &bytes[..split])
            .unwrap()
            .is_empty());
        assert_eq!(
            answer_deltas(&mut decoder, &bytes[split..]).unwrap(),
            vec!["你好"]
        );
        answer_deltas(
            &mut decoder,
            b"data: {\"choices\":[{\"finish_reason\":\"stop\"}]}\n\n",
        )
        .unwrap();
        answer_deltas(&mut decoder, b"data: [DONE]\n\n").unwrap();
        assert_eq!(decoder.finish().1.unwrap(), "stop");
    }

    #[test]
    fn ollama_requires_done_frame_and_extracts_message_content() {
        let mut decoder = StreamDecoder::new("ollama_chat", ReasoningOptions::default());
        assert_eq!(
            answer_deltas(
                &mut decoder,
                b"{\"message\":{\"content\":\"hello\"},\"done\":false}\n"
            )
            .unwrap(),
            vec!["hello"]
        );
        answer_deltas(&mut decoder, b"{\"done\":true}\n").unwrap();
        decoder.finish().1.unwrap();
    }

    #[test]
    fn responses_stream_waits_for_response_completion() {
        let mut decoder = StreamDecoder::new("openai_responses", ReasoningOptions::default());
        let delta = b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"answer\"}\n\n";
        assert_eq!(answer_deltas(&mut decoder, delta).unwrap(), vec!["answer"]);
        answer_deltas(&mut decoder, b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n")
            .unwrap();
        decoder.finish().1.unwrap();
    }

    #[test]
    fn anthropic_ping_does_not_complete_the_message() {
        let mut decoder = StreamDecoder::new("anthropic_messages", ReasoningOptions::default());
        answer_deltas(&mut decoder, b"event: ping\ndata: {\"type\":\"ping\"}\n\n").unwrap();
        assert_eq!(
            answer_deltas(&mut decoder, b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\n")
                .unwrap(),
            vec!["hello"]
        );
        answer_deltas(
            &mut decoder,
            b"data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
        )
        .unwrap();
        answer_deltas(
            &mut decoder,
            b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        )
        .unwrap();
        decoder.finish().1.unwrap();
    }

    #[test]
    fn gemini_finish_reason_closes_the_stream_and_missing_finish_is_truncated() {
        let mut decoder =
            StreamDecoder::new("gemini_generate_content", ReasoningOptions::default());
        assert_eq!(
            answer_deltas(&mut decoder, b"data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n")
                .unwrap(),
            vec!["ok"]
        );
        decoder.finish().1.unwrap();

        let mut truncated =
            StreamDecoder::new("gemini_generate_content", ReasoningOptions::default());
        answer_deltas(
            &mut truncated,
            b"data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"partial\"}]}}]}\n\n",
        )
        .unwrap();
        assert!(matches!(
            truncated.finish().1,
            Err(TransportError::Truncated)
        ));
    }

    #[test]
    fn chat_completions_sends_reasoning_effort_only_when_configured() {
        let mut call: ProviderCall = serde_json::from_value(json!({
            "providerId":"provider", "modelId":"model", "upstreamModelId":"model",
            "providerName":"Local", "modelName":"Local model", "protocol":"openai_chat_completions",
            "baseUrl":"http://127.0.0.1:8080/v1", "connectionKind":"local", "authKind":"none",
            "providerRevision":1, "modelRouteRevision":1, "remoteConfirmed":false, "compatOptions":{}
        })).unwrap();
        let mut input = ChatInput {
            system_prompt: String::new(),
            current_user: "question".into(),
            history: Vec::new(),
            max_output_tokens: None,
            temperature: None,
        };

        let (_, _, body) = chat_request(&call, &input).unwrap();
        for field in ["reasoning_effort", "max_tokens", "max_completion_tokens"] {
            assert!(body.get(field).is_none());
        }
        call.compat_options = json!({"reasoningEffort": "high", "maxTokensField": "max_tokens"});
        let (_, url, body) = chat_request(&call, &input).unwrap();
        assert_eq!(url.path(), "/v1/chat/completions");
        assert_eq!(body["reasoning_effort"], "high");
        assert!(body.get("max_tokens").is_none());
        assert!(body.get("max_completion_tokens").is_none());

        input.max_output_tokens = Some(1600);
        let (_, _, body) = chat_request(&call, &input).unwrap();
        assert_eq!(body["max_tokens"], 1600);
        call.compat_options = json!({});
        let (_, _, body) = chat_request(&call, &input).unwrap();
        assert_eq!(body["max_completion_tokens"], 1600);

        call.protocol = "openai_responses".into();
        assert!(chat_request(&call, &input)
            .unwrap()
            .2
            .get("reasoning_effort")
            .is_none());
    }

    #[test]
    fn gemini_generation_uses_sse_and_the_supplied_budget() {
        let call: ProviderCall = serde_json::from_value(json!({
            "providerId":"provider", "modelId":"model", "upstreamModelId":"models/gemini-2.5-flash",
            "providerName":"Gemini", "modelName":"Gemini 2.5 Flash", "protocol":"gemini_generate_content",
            "baseUrl":"https://example.test/gateway/v1beta", "connectionKind":"remote", "authKind":"gemini_api_key",
            "providerRevision":1, "modelRouteRevision":1, "remoteConfirmed":true, "compatOptions":{}
        })).unwrap();
        let input = ChatInput {
            system_prompt: "system".into(),
            current_user: "user".into(),
            history: vec![("first".into(), "answer".into())],
            max_output_tokens: Some(64),
            temperature: None,
        };
        let (method, url, body) = chat_request(&call, &input).unwrap();
        assert_eq!(method, Method::POST);
        assert_eq!(
            url.path(),
            "/gateway/v1beta/models/gemini-2.5-flash:streamGenerateContent"
        );
        assert_eq!(url.query(), Some("alt=sse"));
        assert_eq!(body["generationConfig"]["maxOutputTokens"], 64);
        assert_eq!(body["contents"][1]["role"], "model");
        assert_eq!(body["contents"][2]["parts"][0]["text"], "user");
    }

    #[test]
    fn a_filter_signal_preserves_text_from_an_earlier_frame_in_the_same_chunk() {
        let mut decoder =
            StreamDecoder::new("openai_chat_completions", ReasoningOptions::default());
        let frames = b"data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\ndata: {\"choices\":[{\"finish_reason\":\"content_filter\"}]}\n\n";
        assert_eq!(
            answer_deltas(&mut decoder, frames).unwrap(),
            vec!["partial"]
        );
        assert!(matches!(
            decoder.take_frame_error(),
            Some(TransportError::Filtered)
        ));
    }

    #[test]
    fn catalog_pages_return_anthropic_and_openai_cursors() {
        let (openai, openai_cursor) = parse_catalog_page(
            "openai_chat_completions",
            json!({"data":[{"id":"model-a"}],"has_more":true}),
        )
        .unwrap();
        assert_eq!(openai[0].upstream_id, "model-a");
        assert_eq!(openai_cursor.as_deref(), Some("model-a"));

        let (anthropic, anthropic_cursor) = parse_catalog_page(
            "anthropic_messages",
            json!({"data":[{"id":"model-b"}],"has_more":true}),
        )
        .unwrap();
        assert_eq!(anthropic[0].upstream_id, "model-b");
        assert_eq!(anthropic_cursor.as_deref(), Some("model-b"));
    }
}
