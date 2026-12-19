//! The LLM matcher: sends subtitle text to an OpenAI-compatible chat
//! endpoint and parses the episode identification out of the reply.

use mntk_core::transport::{Transport, TransportError, UreqTransport};
use serde::Deserialize;
use std::collections::HashSet;

use crate::prompt::{
    GlobalMatchRequest, MatchRequest, SummaryLevel, build_global_prompt, build_prompt,
    build_summary_prompt,
};

/// The system message that sets the model's role.
const SYSTEM_PROMPT: &str = "You identify TV episodes from subtitle text. You reply with a single JSON object and nothing else: no reasoning, no analysis, no preamble.";

/// The system message for the summarizer's role: prose out, never JSON.
const SUMMARY_SYSTEM_PROMPT: &str = "You summarize TV episodes from subtitle text. You reply with the summary itself and nothing else: no preamble, no episode numbers, no JSON.";

/// The system message for the global matcher: the batch's assignment
/// comes back as one JSON object.
const GLOBAL_SYSTEM_PROMPT: &str = "You match summarized TV episodes to their season's episode list. You reply with a single JSON object and nothing else: no reasoning, no analysis, no preamble.";

/// One episode identification.
#[derive(Debug, Clone, PartialEq)]
pub struct MatchResult {
    /// The episode numbers the file contains, in the order they appear in
    /// the file (deduplicated).
    pub episodes: Vec<u32>,
    /// The model's confidence, clamped to 0.0–1.0. A missing confidence
    /// counts as no confidence at all.
    pub confidence: f64,
    /// The model's one-sentence explanation.
    pub reason: String,
}

/// One file's identification in a global, all-files-at-once match.
#[derive(Debug, Clone, PartialEq)]
pub struct FileMatch {
    /// The file's label, as shown in the prompt.
    pub file: String,
    /// The episode numbers the file holds, in the order they appear in
    /// the file (deduplicated).
    pub episodes: Vec<u32>,
    /// The model's confidence, clamped to 0.0–1.0. A missing confidence
    /// counts as no confidence at all.
    pub confidence: f64,
    /// The model's one-sentence explanation.
    pub reason: String,
}

/// Everything that can go wrong matching one file.
#[derive(Debug, thiserror::Error)]
pub enum MatchError {
    /// The endpoint could not be reached (DNS, refused, timeout, TLS...).
    #[error("network error while contacting the LLM: {0}")]
    Transport(String),

    /// The endpoint answered with a non-2xx HTTP status.
    #[error("LLM endpoint returned HTTP status {0}")]
    Http(u16),

    /// The reply could not be understood, even after the retry.
    #[error("could not parse LLM response: {0}")]
    Parse(String),
}

/// A local LLM episode matcher.
///
/// Talks to any OpenAI-compatible `/chat/completions` endpoint (Ollama,
/// llama.cpp, vLLM, LM Studio, ...). The base URL must include the API
/// prefix, e.g. `http://localhost:11434/v1`.
///
/// An optional API key, when set, travels as an `Authorization: Bearer`
/// header — what hosted OpenAI-compatible endpoints expect. Local
/// servers that need no auth are happy without one.
pub struct LlmMatcher {
    base_url: String,
    model: String,
    api_key: Option<String>,
    transport: Box<dyn Transport>,
}

impl LlmMatcher {
    /// Create a matcher using the production ureq transport.
    ///
    /// `api_key`, when `Some`, is sent as an `Authorization: Bearer`
    /// header on every request. Each request gets the transport's
    /// default time budget (30 seconds); [`LlmMatcher::with_timeout`]
    /// configures a different one.
    pub fn new(
        base_url: impl Into<String>,
        model: impl Into<String>,
        api_key: Option<String>,
    ) -> Self {
        Self::with_transport(base_url, model, api_key, Box::new(UreqTransport::new()))
    }

    /// Create a matcher using the production ureq transport with a custom
    /// total time budget per request.
    ///
    /// Slow local models — long prompts, heavy generation — can need far
    /// more than the 30-second default, so the budget is configurable
    /// rather than fixed. Each retry attempt gets the full budget.
    pub fn with_timeout(
        base_url: impl Into<String>,
        model: impl Into<String>,
        api_key: Option<String>,
        timeout: std::time::Duration,
    ) -> Self {
        Self::with_transport(
            base_url,
            model,
            api_key,
            Box::new(UreqTransport::with_timeout(timeout)),
        )
    }

    /// Create a matcher with a custom transport (used by tests).
    pub(crate) fn with_transport(
        base_url: impl Into<String>,
        model: impl Into<String>,
        api_key: Option<String>,
        transport: Box<dyn Transport>,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            model: model.into(),
            api_key,
            transport,
        }
    }

    /// Identifies the episode(s) whose subtitles are in `request`.
    ///
    /// A reply that cannot be parsed is retried once with a sterner
    /// instruction — local models sometimes wrap their JSON in prose on
    /// the first attempt. Transport and HTTP errors are not retried here
    /// (the production transport may still retry rate-limited or
    /// server-errored responses at the HTTP level).
    pub fn match_subtitles(&self, request: &MatchRequest<'_>) -> Result<MatchResult, MatchError> {
        let prompt = build_prompt(request);
        match self.attempt(&prompt) {
            Err(MatchError::Parse(_)) => {
                let sterner = format!(
                    "{prompt}\n\nIMPORTANT: your entire reply must be the JSON object itself — no prose, no markdown fences."
                );
                self.attempt(&sterner)
            }
            result => result,
        }
    }

    /// One matching attempt: one request/response round trip, then the
    /// JSON parse.
    fn attempt(&self, prompt: &str) -> Result<MatchResult, MatchError> {
        let content = self.chat(SYSTEM_PROMPT, prompt)?;
        parse_match_content(&content)
    }

    /// Identifies the episode(s) of every summarized file in one pass.
    ///
    /// The model sees all summaries and the whole episode list at once,
    /// so the assignment is globally consistent: no episode claimed by
    /// two files, each episode to the file that describes it best.
    ///
    /// A reply that cannot be parsed is retried once with a sterner
    /// instruction, as in [`LlmMatcher::match_subtitles`]. Entries with
    /// a repeated or unknown label are ignored leniently — the affected
    /// files simply go unmatched — while a malformed reply fails the
    /// parse and triggers the retry.
    pub fn match_together(
        &self,
        request: &GlobalMatchRequest<'_>,
    ) -> Result<Vec<FileMatch>, MatchError> {
        let prompt = build_global_prompt(request);
        match self.attempt_global(&prompt) {
            Err(MatchError::Parse(_)) => {
                let sterner = format!(
                    "{prompt}\n\nIMPORTANT: your entire reply must be the JSON object itself — no prose, no markdown fences, with exactly one entry per file."
                );
                self.attempt_global(&sterner)
            }
            result => result,
        }
    }

    /// One global matching attempt: one request/response round trip, then
    /// the JSON parse.
    fn attempt_global(&self, prompt: &str) -> Result<Vec<FileMatch>, MatchError> {
        let content = self.chat(GLOBAL_SYSTEM_PROMPT, prompt)?;
        parse_global_content(&content)
    }

    /// One request/response round trip: sends `prompt` under the `system`
    /// role and returns the raw content of the first choice.
    fn chat(&self, system: &str, prompt: &str) -> Result<String, MatchError> {
        let url = format!("{}/chat/completions", self.base_url.trim_end_matches('/'));
        let body = serde_json::json!({
            "model": self.model,
            "temperature": 0,
            "messages": [
                { "role": "system", "content": system },
                { "role": "user", "content": prompt },
            ],
        });

        // Hosted OpenAI-compatible endpoints authenticate with a bearer
        // token; local servers (Ollama, llama.cpp, ...) ignore it.
        let bearer = self.api_key.as_deref().map(|key| format!("Bearer {key}"));
        let mut headers: Vec<(&str, &str)> = vec![("content-type", "application/json")];
        if let Some(bearer) = bearer.as_deref() {
            headers.push(("authorization", bearer));
        }

        let response = self
            .transport
            .request("POST", &url, &headers, Some(&body.to_string()))
            .map_err(|error: TransportError| MatchError::Transport(error.to_string()))?;
        if !(200..300).contains(&response.status) {
            return Err(MatchError::Http(response.status));
        }

        let parsed: ChatResponse = serde_json::from_str(&response.body)
            .map_err(|error| MatchError::Parse(format!("endpoint response: {error}")))?;
        let choice = parsed
            .choices
            .first()
            .ok_or_else(|| MatchError::Parse("endpoint response carried no choices".to_string()))?;
        Ok(choice.message.content.as_text())
    }

    /// Summarizes the subtitle text of one file at the given brevity.
    ///
    /// Unlike matching, there is no reply contract to enforce: the model
    /// answers with prose, so the reply is returned trimmed and never
    /// retried. An empty reply is a parse error — a summary is the whole
    /// product, and a file without one cannot be matched. Used by
    /// `mntk tv --summarize`, whose reader matches the summary to episode
    /// descriptions by hand, and by the summarize pass of
    /// [`LlmMatcher::match_together`].
    pub fn summarize(&self, subtitles: &str, level: SummaryLevel) -> Result<String, MatchError> {
        let prompt = build_summary_prompt(subtitles, level);
        let content = self.chat(SUMMARY_SYSTEM_PROMPT, &prompt)?;
        let summary = content.trim();
        if summary.is_empty() {
            return Err(MatchError::Parse(
                "the model returned an empty summary".to_string(),
            ));
        }
        Ok(summary.to_string())
    }
}

/// The OpenAI-compatible chat completion response (only what mntk reads).
#[derive(Debug, Deserialize)]
struct ChatResponse {
    choices: Vec<Choice>,
}

#[derive(Debug, Deserialize)]
struct Choice {
    message: Message,
}

#[derive(Debug, Deserialize)]
struct Message {
    content: Content,
}

/// Chat message content: a plain string on most servers, a list of parts
/// on others.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Content {
    Text(String),
    Parts(Vec<Part>),
}

#[derive(Debug, Deserialize)]
struct Part {
    text: String,
}

impl Content {
    fn as_text(&self) -> String {
        match self {
            Self::Text(text) => text.clone(),
            Self::Parts(parts) => parts
                .iter()
                .map(|part| part.text.as_str())
                .collect::<Vec<_>>()
                .join(""),
        }
    }
}

/// The JSON shape the prompt asks the model for.
#[derive(Debug, Deserialize)]
struct MatchJson {
    episodes: Vec<u32>,
    #[serde(default)]
    confidence: Option<f64>,
    #[serde(default)]
    reason: Option<String>,
}

/// Parses the model's reply into a [`MatchResult`].
///
/// Markdown fences and surrounding prose are tolerated: the first `{...}`
/// span of the reply is the JSON candidate.
fn parse_match_content(content: &str) -> Result<MatchResult, MatchError> {
    let candidate = extract_json_object(content)
        .ok_or_else(|| MatchError::Parse("reply contained no JSON object".to_string()))?;
    let parsed: MatchJson = serde_json::from_str(candidate)
        .map_err(|error| MatchError::Parse(format!("match JSON: {error}")))?;

    // Deduplicate while keeping the file order the model reported.
    let mut episodes: Vec<u32> = Vec::new();
    for episode in parsed.episodes {
        if !episodes.contains(&episode) {
            episodes.push(episode);
        }
    }

    Ok(MatchResult {
        episodes,
        confidence: parsed.confidence.unwrap_or(0.0).clamp(0.0, 1.0),
        reason: parsed.reason.unwrap_or_default(),
    })
}

/// The JSON shape the global prompt asks the model for.
#[derive(Debug, Deserialize)]
struct GlobalMatchJson {
    matches: Vec<GlobalMatchEntry>,
}

/// One entry of the global match: a file label and its identification.
#[derive(Debug, Deserialize)]
struct GlobalMatchEntry {
    file: String,
    #[serde(default)]
    episodes: Vec<u32>,
    #[serde(default)]
    confidence: Option<f64>,
    #[serde(default)]
    reason: Option<String>,
}

/// Parses the model's global reply into one [`FileMatch`] per file.
///
/// Markdown fences and surrounding prose are tolerated, as in
/// [`parse_match_content`]. Entries are deduplicated by label (the
/// first wins). Unknown labels — a mangled or invented one — are kept
/// here: the caller only ever looks up the labels it sent, so such an
/// entry simply leaves its file unmatched.
fn parse_global_content(content: &str) -> Result<Vec<FileMatch>, MatchError> {
    let candidate = extract_json_object(content)
        .ok_or_else(|| MatchError::Parse("reply contained no JSON object".to_string()))?;
    let parsed: GlobalMatchJson = serde_json::from_str(candidate)
        .map_err(|error| MatchError::Parse(format!("global match JSON: {error}")))?;

    let mut matches: Vec<FileMatch> = Vec::new();
    let mut seen_labels = HashSet::new();
    for entry in parsed.matches {
        if !seen_labels.insert(entry.file.clone()) {
            continue;
        }
        // Deduplicate while keeping the file order the model reported.
        let mut episodes: Vec<u32> = Vec::new();
        for episode in entry.episodes {
            if !episodes.contains(&episode) {
                episodes.push(episode);
            }
        }
        matches.push(FileMatch {
            file: entry.file,
            episodes,
            confidence: entry.confidence.unwrap_or(0.0).clamp(0.0, 1.0),
            reason: entry.reason.unwrap_or_default(),
        });
    }
    Ok(matches)
}

/// The first `{...}` span of `content`, if there is one.
fn extract_json_object(content: &str) -> Option<&str> {
    let start = content.find('{')?;
    let end = content.rfind('}')?;
    (end > start).then(|| &content[start..=end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prompt::FileSummary;
    use mntk_core::source::EpisodeInfo;
    use mntk_core::transport::TransportResponse;
    use std::cell::RefCell;

    /// What a [`MockTransport`] hands back, one response per request.
    #[derive(Default)]
    struct MockState {
        responses: std::collections::VecDeque<TransportResponse>,
        error: Option<String>,
        last_url: Option<String>,
        last_body: Option<String>,
        last_headers: Vec<(String, String)>,
        requests: usize,
    }

    /// In-memory transport for tests.
    ///
    /// Clones share state, so a test can keep a handle to inspect requests
    /// after the matcher has consumed its own clone.
    #[derive(Clone, Default)]
    struct MockTransport {
        state: std::rc::Rc<RefCell<MockState>>,
    }

    impl MockTransport {
        /// A transport answering each request with the next body.
        fn with_replies<S: AsRef<str>>(bodies: &[S]) -> Self {
            let transport = Self::default();
            for body in bodies {
                transport
                    .state
                    .borrow_mut()
                    .responses
                    .push_back(TransportResponse {
                        status: 200,
                        body: body.as_ref().to_string(),
                    });
            }
            transport
        }

        fn with_status(code: u16) -> Self {
            let transport = Self::default();
            transport
                .state
                .borrow_mut()
                .responses
                .push_back(TransportResponse {
                    status: code,
                    body: String::new(),
                });
            transport
        }

        fn failing(message: &str) -> Self {
            let transport = Self::default();
            transport.state.borrow_mut().error = Some(message.to_string());
            transport
        }

        fn last_url(&self) -> Option<String> {
            self.state.borrow().last_url.clone()
        }

        fn last_body(&self) -> Option<String> {
            self.state.borrow().last_body.clone()
        }

        fn last_headers(&self) -> Vec<(String, String)> {
            self.state.borrow().last_headers.clone()
        }

        fn requests(&self) -> usize {
            self.state.borrow().requests
        }
    }

    impl Transport for MockTransport {
        fn request(
            &self,
            _method: &str,
            url: &str,
            headers: &[(&str, &str)],
            body: Option<&str>,
        ) -> Result<TransportResponse, TransportError> {
            let mut state = self.state.borrow_mut();
            state.last_url = Some(url.to_string());
            state.last_body = body.map(str::to_string);
            state.last_headers = headers
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
                .collect();
            state.requests += 1;
            if let Some(error) = state.error.clone() {
                return Err(TransportError(error));
            }
            Ok(state.responses.pop_front().expect("no response configured"))
        }
    }

    /// Wraps `content` in the OpenAI chat-completion envelope.
    fn reply(content: &str) -> String {
        serde_json::json!({
            "choices": [{ "message": { "role": "assistant", "content": content } }]
        })
        .to_string()
    }

    fn matcher(transport: MockTransport) -> LlmMatcher {
        matcher_with_key(transport, None)
    }

    fn matcher_with_key(transport: MockTransport, api_key: Option<&str>) -> LlmMatcher {
        LlmMatcher::with_transport(
            "http://localhost:11434/v1/",
            "llama3",
            api_key.map(str::to_string),
            Box::new(transport),
        )
    }

    fn episodes() -> Vec<EpisodeInfo> {
        vec![
            EpisodeInfo {
                season: 1,
                number: 1,
                title: Some("Pilot".to_string()),
                plot: None,
                runtime_minutes: None,
            },
            EpisodeInfo {
                season: 1,
                number: 2,
                title: Some("The Cat's in the Bag...".to_string()),
                plot: None,
                runtime_minutes: None,
            },
        ]
    }

    fn request<'a>(subtitles: &'a str, episodes: &'a [EpisodeInfo]) -> MatchRequest<'a> {
        MatchRequest {
            show: "Breaking Bad",
            year: Some(2008),
            season: 1,
            episodes,
            file_duration: None,
            subtitles,
        }
    }

    #[test]
    fn request_is_an_openai_chat_completion() {
        let mock = MockTransport::with_replies(&[reply(
            r#"{"episodes": [1], "confidence": 0.9, "reason": "pilot"}"#,
        )]);
        let matcher = matcher(mock.clone());
        let episodes = episodes();
        matcher
            .match_subtitles(&request("I am the one who knocks.", &episodes))
            .unwrap();

        // Trailing slash on the base URL is trimmed; the path is appended.
        assert_eq!(
            mock.last_url().as_deref(),
            Some("http://localhost:11434/v1/chat/completions")
        );

        let body: serde_json::Value =
            serde_json::from_str(&mock.last_body().expect("a body was sent")).unwrap();
        assert_eq!(body["model"], "llama3");
        assert_eq!(body["temperature"], 0);
        assert_eq!(body["messages"][0]["role"], "system");
        // The system message also forbids reasoning and preamble, not
        // just non-JSON replies.
        let system = body["messages"][0]["content"].as_str().unwrap();
        assert!(system.contains("no reasoning"), "{system}");
        assert_eq!(body["messages"][1]["role"], "user");
        let prompt = body["messages"][1]["content"].as_str().unwrap();
        assert!(prompt.contains("Breaking Bad"), "{prompt}");
        assert!(prompt.contains("I am the one who knocks."), "{prompt}");

        // The JSON content type is still set even without an API key.
        assert!(
            mock.last_headers()
                .iter()
                .any(|(name, value)| name.eq_ignore_ascii_case("content-type")
                    && value == "application/json")
        );
        assert!(
            !mock
                .last_headers()
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("authorization")),
            "no key means no authorization header: {:?}",
            mock.last_headers()
        );
    }

    #[test]
    fn api_key_travels_in_the_authorization_header() {
        let mock = MockTransport::with_replies(&[reply(
            r#"{"episodes": [1], "confidence": 0.9, "reason": "pilot"}"#,
        )]);
        let matcher = matcher_with_key(mock.clone(), Some("sk-test-key"));
        let episodes = episodes();
        matcher
            .match_subtitles(&request("I am the one who knocks.", &episodes))
            .unwrap();

        assert!(
            mock.last_headers()
                .iter()
                .any(|(name, value)| name.eq_ignore_ascii_case("authorization")
                    && value == "Bearer sk-test-key"),
            "headers: {:?}",
            mock.last_headers()
        );
        // The content type survives alongside the bearer token.
        assert!(
            mock.last_headers()
                .iter()
                .any(|(name, value)| name.eq_ignore_ascii_case("content-type")
                    && value == "application/json")
        );
    }

    #[test]
    fn parses_a_plain_json_reply() {
        let matcher = matcher(MockTransport::with_replies(&[reply(
            r#"{"episodes": [2], "confidence": 0.85, "reason": "cat's in the bag plot"}"#,
        )]));
        let episodes = episodes();
        let result = matcher
            .match_subtitles(&request("text", &episodes))
            .unwrap();

        assert_eq!(result.episodes, vec![2]);
        assert!((result.confidence - 0.85).abs() < f64::EPSILON);
        assert_eq!(result.reason, "cat's in the bag plot");
    }

    #[test]
    fn strips_markdown_fences() {
        let matcher = matcher(MockTransport::with_replies(&[reply(&format!(
            "```json\n{}\n```",
            r#"{"episodes": [1], "confidence": 0.5, "reason": "r"}"#
        ))]));
        let episodes = episodes();
        let result = matcher
            .match_subtitles(&request("text", &episodes))
            .unwrap();
        assert_eq!(result.episodes, vec![1]);
    }

    #[test]
    fn extracts_json_from_surrounding_prose() {
        let matcher = matcher(MockTransport::with_replies(&[reply(&format!(
            "Sure! Here is the answer:\n{}\nHope that helps!",
            r#"{"episodes": [1, 2], "confidence": 0.7, "reason": "both"}"#
        ))]));
        let episodes = episodes();
        let result = matcher
            .match_subtitles(&request("text", &episodes))
            .unwrap();
        assert_eq!(result.episodes, vec![1, 2]);
    }

    #[test]
    fn accepts_content_sent_as_parts() {
        // Some servers send content as a list of {type, text} parts.
        let body = serde_json::json!({
            "choices": [{ "message": { "content": [
                { "type": "text", "text": r#"{"episodes""# },
                { "type": "text", "text": r#": [1], "confidence": 0.4, "reason": "split"}"# },
            ] } }]
        })
        .to_string();
        let matcher = matcher(MockTransport::with_replies(&[&body]));
        let episodes = episodes();
        let result = matcher
            .match_subtitles(&request("text", &episodes))
            .unwrap();
        assert_eq!(result.episodes, vec![1]);
    }

    #[test]
    fn missing_confidence_and_reason_default() {
        let matcher = matcher(MockTransport::with_replies(&[reply(
            r#"{"episodes": [1]}"#,
        )]));
        let episodes = episodes();
        let result = matcher
            .match_subtitles(&request("text", &episodes))
            .unwrap();
        assert_eq!(result.episodes, vec![1]);
        assert_eq!(result.confidence, 0.0);
        assert_eq!(result.reason, "");
    }

    #[test]
    fn confidence_is_clamped_to_unit_range() {
        // A model answering "95" (percent) still reads as fully confident;
        // garbage negatives read as no confidence.
        for (raw, expected) in [("95", 1.0), ("-0.2", 0.0), ("1.0", 1.0)] {
            let body = format!(r#"{{"episodes": [1], "confidence": {raw}, "reason": ""}}"#);
            let matcher = matcher(MockTransport::with_replies(&[&reply(&body)]));
            let episodes = episodes();
            let result = matcher
                .match_subtitles(&request("text", &episodes))
                .unwrap();
            assert!(
                (result.confidence - expected).abs() < f64::EPSILON,
                "confidence {raw} became {}",
                result.confidence
            );
        }
    }

    #[test]
    fn duplicate_episodes_are_deduplicated_in_order() {
        let matcher = matcher(MockTransport::with_replies(&[reply(
            r#"{"episodes": [2, 1, 2], "confidence": 0.9, "reason": "r"}"#,
        )]));
        let episodes = episodes();
        let result = matcher
            .match_subtitles(&request("text", &episodes))
            .unwrap();
        assert_eq!(result.episodes, vec![2, 1]);
    }

    #[test]
    fn unparseable_reply_is_retried_once() {
        let mock = MockTransport::with_replies(&[
            reply("It looks like episode 2 to me, no JSON I'm afraid."),
            reply(r#"{"episodes": [2], "confidence": 0.8, "reason": "second try"}"#),
        ]);
        let matcher = matcher(mock.clone());
        let episodes = episodes();
        let result = matcher
            .match_subtitles(&request("text", &episodes))
            .unwrap();

        assert_eq!(result.episodes, vec![2]);
        assert_eq!(mock.requests(), 2, "exactly one retry");
        // The retry carries the sterner instruction.
        assert!(mock.last_body().unwrap().contains("IMPORTANT"));
    }

    #[test]
    fn parse_failure_after_retry_is_an_error() {
        let mock =
            MockTransport::with_replies(&[reply("no JSON here"), reply("still no JSON {here")]);
        let matcher = matcher(mock.clone());
        let episodes = episodes();
        let err = matcher
            .match_subtitles(&request("text", &episodes))
            .unwrap_err();

        assert!(matches!(err, MatchError::Parse(_)), "{err:?}");
        assert_eq!(mock.requests(), 2);
    }

    #[test]
    fn malformed_match_json_is_retried() {
        // Valid envelope, but the match JSON lacks the episodes field.
        let mock = MockTransport::with_replies(&[
            reply(r#"{"confidence": 0.9}"#),
            reply(r#"{"episodes": [1], "confidence": 0.9, "reason": "r"}"#),
        ]);
        let matcher = matcher(mock.clone());
        let episodes = episodes();
        let result = matcher
            .match_subtitles(&request("text", &episodes))
            .unwrap();
        assert_eq!(result.episodes, vec![1]);
        assert_eq!(mock.requests(), 2);
    }

    #[test]
    fn http_errors_are_not_retried() {
        let mock = MockTransport::with_status(429);
        let matcher = matcher(mock.clone());
        let episodes = episodes();
        let err = matcher
            .match_subtitles(&request("text", &episodes))
            .unwrap_err();

        assert!(matches!(err, MatchError::Http(429)), "{err:?}");
        assert_eq!(mock.requests(), 1);
    }

    #[test]
    fn transport_failures_are_errors() {
        let matcher = matcher(MockTransport::failing("connection refused"));
        let episodes = episodes();
        let err = matcher
            .match_subtitles(&request("text", &episodes))
            .unwrap_err();
        match err {
            MatchError::Transport(detail) => assert_eq!(detail, "connection refused"),
            other => panic!("expected Transport, got {other:?}"),
        }
    }

    #[test]
    fn empty_choices_is_a_parse_error() {
        let matcher = matcher(MockTransport::with_replies(&[
            r#"{"choices": []}"#,
            r#"{"choices": []}"#,
        ]));
        let episodes = episodes();
        let err = matcher
            .match_subtitles(&request("text", &episodes))
            .unwrap_err();
        assert!(matches!(err, MatchError::Parse(_)), "{err:?}");
    }

    #[test]
    fn summarize_sends_a_chat_request() {
        let mock = MockTransport::with_replies(&[reply("Two men cook meth in an RV.")]);
        let matcher = matcher(mock.clone());
        let summary = matcher
            .summarize("I am the one who knocks.", SummaryLevel::Short)
            .unwrap();

        assert_eq!(summary, "Two men cook meth in an RV.");
        // Trailing slash on the base URL is trimmed; the path is appended.
        assert_eq!(
            mock.last_url().as_deref(),
            Some("http://localhost:11434/v1/chat/completions")
        );

        let body: serde_json::Value =
            serde_json::from_str(&mock.last_body().expect("a body was sent")).unwrap();
        assert_eq!(body["model"], "llama3");
        assert_eq!(body["temperature"], 0);
        let system = body["messages"][0]["content"].as_str().unwrap();
        assert!(system.contains("summarize"), "{system}");
        assert_eq!(body["messages"][1]["role"], "user");
        let prompt = body["messages"][1]["content"].as_str().unwrap();
        assert!(prompt.contains("I am the one who knocks."), "{prompt}");
        // The summary reply is prose: no JSON contract is posed.
        assert!(!prompt.contains("\"episodes\""), "{prompt}");
    }

    #[test]
    fn summarize_level_reaches_the_prompt() {
        let mock = MockTransport::with_replies(&[reply("A summary.")]);
        matcher(mock.clone())
            .summarize("text", SummaryLevel::Detailed)
            .unwrap();
        let body: serde_json::Value =
            serde_json::from_str(&mock.last_body().expect("a body was sent")).unwrap();
        let prompt = body["messages"][1]["content"].as_str().unwrap();
        assert!(prompt.contains("paragraphs"), "{prompt}");
    }

    #[test]
    fn summarize_trims_surrounding_whitespace() {
        let matcher = matcher(MockTransport::with_replies(&[reply(
            "\n  A short summary.\n\n",
        )]));
        assert_eq!(
            matcher.summarize("text", SummaryLevel::Short).unwrap(),
            "A short summary."
        );
    }

    #[test]
    fn summarize_http_errors_are_not_retried() {
        let mock = MockTransport::with_status(500);
        let matcher = matcher(mock.clone());
        let err = matcher.summarize("text", SummaryLevel::Short).unwrap_err();

        assert!(matches!(err, MatchError::Http(500)), "{err:?}");
        assert_eq!(mock.requests(), 1);
    }

    #[test]
    fn summarize_transport_failures_are_errors() {
        let matcher = matcher(MockTransport::failing("connection refused"));
        let err = matcher.summarize("text", SummaryLevel::Short).unwrap_err();
        match err {
            MatchError::Transport(detail) => assert_eq!(detail, "connection refused"),
            other => panic!("expected Transport, got {other:?}"),
        }
    }

    #[test]
    fn summarize_empty_choices_is_a_parse_error() {
        let matcher = matcher(MockTransport::with_replies(&[r#"{"choices": []}"#]));
        let err = matcher.summarize("text", SummaryLevel::Short).unwrap_err();
        assert!(matches!(err, MatchError::Parse(_)), "{err:?}");
    }

    #[test]
    fn summarize_rejects_an_empty_reply() {
        // A summary is the whole product: whitespace-only counts as no
        // summary at all, and the file cannot be matched afterwards.
        let matcher = matcher(MockTransport::with_replies(&[reply("  \n  ")]));
        let err = matcher.summarize("text", SummaryLevel::Short).unwrap_err();
        assert!(matches!(err, MatchError::Parse(_)), "{err:?}");
    }

    fn global_request<'a>(
        files: &'a [FileSummary<'a>],
        episodes: &'a [EpisodeInfo],
    ) -> GlobalMatchRequest<'a> {
        GlobalMatchRequest {
            show: "Breaking Bad",
            year: Some(2008),
            season: 1,
            episodes,
            files,
        }
    }

    #[test]
    fn match_together_sends_a_chat_request() {
        let mock = MockTransport::with_replies(&[reply(
            r#"{"matches": [{"file": "kxt", "episodes": [1], "confidence": 0.9, "reason": "pilot"}]}"#,
        )]);
        let matcher = matcher(mock.clone());
        let episodes = episodes();
        let files = [FileSummary {
            id: "kxt",
            duration: None,
            summary: "A chemistry teacher starts cooking meth.",
        }];
        let result = matcher
            .match_together(&global_request(&files, &episodes))
            .unwrap();

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].file, "kxt");
        assert_eq!(result[0].episodes, vec![1]);
        assert_eq!(
            mock.last_url().as_deref(),
            Some("http://localhost:11434/v1/chat/completions")
        );

        let body: serde_json::Value =
            serde_json::from_str(&mock.last_body().expect("a body was sent")).unwrap();
        assert_eq!(body["model"], "llama3");
        assert_eq!(body["temperature"], 0);
        let system = body["messages"][0]["content"].as_str().unwrap();
        assert!(system.contains("JSON object"), "{system}");
        let prompt = body["messages"][1]["content"].as_str().unwrap();
        // The whole batch rides in one prompt: summaries and episode list.
        assert!(
            prompt.contains("A chemistry teacher starts cooking meth."),
            "{prompt}"
        );
        assert!(
            prompt.contains("\"Breaking Bad\" (2008), season 1"),
            "{prompt}"
        );
        assert!(prompt.contains("- E1: \"Pilot\""), "{prompt}");
    }

    #[test]
    fn match_together_parses_entries_and_defaults() {
        // Prose around the JSON, repeated episodes, and entries missing
        // optional fields: all tolerated.
        let mock = MockTransport::with_replies(&[reply(&format!(
            "Sure!\n{}\nHope that helps!",
            r#"{"matches": [{"file": "mzp", "episodes": [3, 3]}, {"file": "kxt"}]}"#
        ))]);
        let matcher = matcher(mock.clone());
        let episodes = episodes();
        let files = [
            FileSummary {
                id: "kxt",
                duration: None,
                summary: "s1",
            },
            FileSummary {
                id: "mzp",
                duration: None,
                summary: "s2",
            },
        ];
        let result = matcher
            .match_together(&global_request(&files, &episodes))
            .unwrap();

        assert_eq!(result.len(), 2);
        let second = result.iter().find(|m| m.file == "mzp").expect("mzp");
        assert_eq!(second.episodes, vec![3], "repeated episodes deduplicate");
        let first = result.iter().find(|m| m.file == "kxt").expect("kxt");
        assert!(first.episodes.is_empty());
        assert_eq!(first.confidence, 0.0, "missing confidence is zero");
        assert_eq!(first.reason, "", "missing reason is empty");
    }

    #[test]
    fn match_together_drops_repeated_labels_and_keeps_unknown_ones() {
        let mock = MockTransport::with_replies(&[reply(
            r#"{"matches": [
                {"file": "kxt", "episodes": [1], "confidence": 0.9},
                {"file": "kxt", "episodes": [2], "confidence": 0.1},
                {"file": "zzq", "episodes": [3], "confidence": 0.8}
            ]}"#,
        )]);
        let matcher = matcher(mock.clone());
        let episodes = episodes();
        let files = [FileSummary {
            id: "kxt",
            duration: None,
            summary: "s",
        }];
        let result = matcher
            .match_together(&global_request(&files, &episodes))
            .unwrap();

        // The second entry for kxt loses, and the unknown label zzq is
        // kept: the caller only looks up the labels it sent, so such an
        // entry simply goes unused.
        assert_eq!(result.len(), 2);
        let kxt = result.iter().find(|m| m.file == "kxt").expect("kxt");
        assert_eq!(kxt.episodes, vec![1]);
        assert!((kxt.confidence - 0.9).abs() < f64::EPSILON);
        assert!(result.iter().any(|m| m.file == "zzq"));
    }

    #[test]
    fn match_together_clamps_confidence() {
        let mock = MockTransport::with_replies(&[reply(
            r#"{"matches": [
                {"file": "kxt", "episodes": [1], "confidence": 95},
                {"file": "mzp", "episodes": [2], "confidence": -0.2}
            ]}"#,
        )]);
        let matcher = matcher(mock.clone());
        let episodes = episodes();
        let files = [
            FileSummary {
                id: "kxt",
                duration: None,
                summary: "s1",
            },
            FileSummary {
                id: "mzp",
                duration: None,
                summary: "s2",
            },
        ];
        let result = matcher
            .match_together(&global_request(&files, &episodes))
            .unwrap();

        assert_eq!(
            result.iter().find(|m| m.file == "kxt").unwrap().confidence,
            1.0
        );
        assert_eq!(
            result.iter().find(|m| m.file == "mzp").unwrap().confidence,
            0.0
        );
    }

    #[test]
    fn match_together_retries_a_prose_reply_once() {
        let mock = MockTransport::with_replies(&[
            reply("I think file 1 is the pilot, but no JSON I'm afraid."),
            reply(
                r#"{"matches": [{"file": "kxt", "episodes": [1], "confidence": 0.8, "reason": "r"}]}"#,
            ),
        ]);
        let matcher = matcher(mock.clone());
        let episodes = episodes();
        let files = [FileSummary {
            id: "kxt",
            duration: None,
            summary: "s",
        }];
        let result = matcher
            .match_together(&global_request(&files, &episodes))
            .unwrap();

        assert_eq!(result.len(), 1);
        assert_eq!(mock.requests(), 2, "exactly one retry");
        // The retry carries the sterner instruction.
        assert!(mock.last_body().unwrap().contains("IMPORTANT"));
    }

    #[test]
    fn match_together_parse_failure_after_retry_is_an_error() {
        let mock =
            MockTransport::with_replies(&[reply("no JSON here"), reply("still no JSON {here")]);
        let matcher = matcher(mock.clone());
        let episodes = episodes();
        let files = [FileSummary {
            id: "kxt",
            duration: None,
            summary: "s",
        }];
        let err = matcher
            .match_together(&global_request(&files, &episodes))
            .unwrap_err();

        assert!(matches!(err, MatchError::Parse(_)), "{err:?}");
        assert_eq!(mock.requests(), 2);
    }

    #[test]
    fn match_together_malformed_json_is_retried() {
        // Valid envelope, but the match JSON lacks the matches field.
        let mock = MockTransport::with_replies(&[
            reply(r#"{"confidence": 0.9}"#),
            reply(r#"{"matches": [{"file": "kxt", "episodes": [1]}]}"#),
        ]);
        let matcher = matcher(mock.clone());
        let episodes = episodes();
        let files = [FileSummary {
            id: "kxt",
            duration: None,
            summary: "s",
        }];
        let result = matcher
            .match_together(&global_request(&files, &episodes))
            .unwrap();

        assert_eq!(result.len(), 1);
        assert_eq!(mock.requests(), 2);
    }

    #[test]
    fn match_together_http_errors_are_not_retried() {
        let mock = MockTransport::with_status(429);
        let matcher = matcher(mock.clone());
        let episodes = episodes();
        let files = [FileSummary {
            id: "kxt",
            duration: None,
            summary: "s",
        }];
        let err = matcher
            .match_together(&global_request(&files, &episodes))
            .unwrap_err();

        assert!(matches!(err, MatchError::Http(429)), "{err:?}");
        assert_eq!(mock.requests(), 1);
    }

    #[test]
    fn match_together_transport_failures_are_errors() {
        let matcher = matcher(MockTransport::failing("connection refused"));
        let episodes = episodes();
        let files = [FileSummary {
            id: "kxt",
            duration: None,
            summary: "s",
        }];
        let err = matcher
            .match_together(&global_request(&files, &episodes))
            .unwrap_err();
        match err {
            MatchError::Transport(detail) => assert_eq!(detail, "connection refused"),
            other => panic!("expected Transport, got {other:?}"),
        }
    }
}
