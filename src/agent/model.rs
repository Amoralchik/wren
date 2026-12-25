//! The one model interface, and its OpenAI-compatible implementation.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::json;

/// One chat message, in the `OpenAI` chat-completions shape.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl Message {
    fn text(role: &str, content: &str) -> Self {
        Self {
            role: role.to_owned(),
            content: Some(content.to_owned()),
            tool_calls: None,
            tool_call_id: None,
        }
    }

    pub fn system(content: &str) -> Self {
        Self::text("system", content)
    }

    pub fn user(content: &str) -> Self {
        Self::text("user", content)
    }

    pub fn assistant(content: &str) -> Self {
        Self::text("assistant", content)
    }

    pub fn calls_tools(&self) -> bool {
        self.tool_calls.iter().flatten().next().is_some()
    }

    pub fn tool_result(tool_call_id: &str, content: &str) -> Self {
        Self {
            tool_call_id: Some(tool_call_id.to_owned()),
            ..Self::text("tool", content)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type", default = "function_kind")]
    pub kind: String,
    pub function: FunctionCall,
}

fn function_kind() -> String {
    "function".to_owned()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FunctionCall {
    pub name: String,
    /// The arguments as a JSON string, as the API sends them.
    pub arguments: String,
}

/// A tool the model may call.
#[derive(Debug, Serialize)]
pub struct ToolSpec {
    #[serde(rename = "type")]
    kind: &'static str,
    function: FunctionSpec,
}

#[derive(Debug, Serialize)]
struct FunctionSpec {
    name: &'static str,
    description: &'static str,
    parameters: serde_json::Value,
}

impl ToolSpec {
    pub fn function(
        name: &'static str,
        description: &'static str,
        parameters: serde_json::Value,
    ) -> Self {
        Self {
            kind: "function",
            function: FunctionSpec {
                name,
                description,
                parameters,
            },
        }
    }
}

/// What the model answered, and what the call cost when the provider says.
#[derive(Debug)]
pub struct Reply {
    pub message: Message,
    pub cost_usd: Option<f64>,
    /// Why the model stopped, such as `stop`, `length` or `content_filter`.
    pub finish_reason: Option<String>,
    /// What some models say instead of an answer.
    pub refusal: Option<String>,
}

impl Reply {
    /// Why this reply is of no use, if so. Without an answer it needs tool
    /// calls, and those only count when they were allowed.
    pub fn problem(&self, may_call_tools: bool) -> Option<ModelError> {
        let finish_reason = self.finish_reason.as_deref();
        if finish_reason == Some("error") {
            let text = "the model provider broke off in the middle of the answer";
            return Some(ModelError::passing(text.to_owned()));
        }
        let calls_tools = may_call_tools && self.message.calls_tools();
        let content = self.message.content.as_deref().unwrap_or_default();
        if calls_tools || !content.trim().is_empty() {
            return None;
        }
        if let Some(refusal) = &self.refusal {
            let refusal = super::truncate(refusal, 500);
            return Some(ModelError::lasting(format!("the model refused: {refusal}")));
        }
        Some(match finish_reason {
            Some("content_filter") => ModelError::lasting(
                "the model provider's content filter held the answer back".to_owned(),
            ),
            Some("length") => ModelError::passing(
                "the model reached its length limit before it answered".to_owned(),
            ),
            _ => ModelError::passing("the model gave an empty answer".to_owned()),
        })
    }

    /// Why the answer is not complete, if so.
    pub fn cut_off(&self) -> Option<String> {
        let by = match self.finish_reason.as_deref()? {
            "length" => "the model's length limit",
            "content_filter" => "the model provider's content filter",
            _ => return None,
        };
        (!self.message.calls_tools()).then(|| format!("the answer was cut off by {by}"))
    }
}

/// The only thing the agent loop knows about a model.
pub trait Model {
    fn complete(&self, request: &Request) -> Result<Reply, ModelError>;
}

pub struct Request<'a> {
    pub messages: &'a [Message],
    pub tools: &'a [ToolSpec],
    pub may_call_tools: bool,
    pub timeout: Duration,
}

#[derive(Debug, PartialEq)]
pub struct ModelError {
    pub text: String,
    /// Whether trying again later may help.
    pub passing: bool,
}

impl ModelError {
    fn lasting(text: String) -> Self {
        Self {
            text,
            passing: false,
        }
    }

    fn passing(text: String) -> Self {
        Self {
            text,
            passing: true,
        }
    }
}

/// Any server that speaks the `OpenAI` chat-completions API (`OpenRouter` by default).
pub struct OpenAiCompatible {
    agent: ureq::Agent,
    url: String,
    api_key: String,
    model: String,
}

impl OpenAiCompatible {
    pub fn new(api_base: &str, api_key: String, model: String) -> Self {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .into();
        Self {
            agent,
            url: format!("{}/chat/completions", api_base.trim_end_matches('/')),
            api_key,
            model,
        }
    }
}

#[derive(Deserialize)]
struct ChatResponse {
    choices: Vec<Choice>,
    #[serde(default)]
    usage: Option<Usage>,
}

#[derive(Deserialize)]
struct Choice {
    message: Answer,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct Answer {
    #[serde(flatten)]
    message: Message,
    #[serde(default)]
    refusal: Option<String>,
}

#[derive(Deserialize)]
struct Usage {
    /// `OpenRouter` reports the cost of the call in USD here.
    #[serde(default)]
    cost: Option<f64>,
}

impl Model for OpenAiCompatible {
    fn complete(&self, request: &Request) -> Result<Reply, ModelError> {
        let mut body = json!({
            "model": self.model,
            "messages": request.messages,
        });
        // Some providers refuse an empty list.
        if !request.tools.is_empty() {
            body["tools"] = json!(request.tools);
        }
        if !request.may_call_tools && !request.tools.is_empty() {
            // The tools stay listed: some providers refuse a conversation
            // with tool calls in it otherwise.
            body["tool_choice"] = json!("none");
        }

        let mut response = self
            .agent
            .post(&self.url)
            .config()
            .timeout_global(Some(request.timeout))
            .build()
            .header("Authorization", &format!("Bearer {}", self.api_key))
            .send_json(&body)
            .map_err(|error| ModelError::passing(format!("model request failed: {error}")))?;

        let status = response.status();
        let text = response.body_mut().read_to_string().map_err(|error| {
            ModelError::passing(format!("could not read the model response: {error}"))
        })?;

        let said = super::truncate(&text, 500);
        if status.as_u16() == 401 {
            return Err(ModelError::lasting(format!(
                "the model provider refused the API key (401). Check WREN_API_KEY, \
                 the API key in `wren ui` settings. It said: {said}"
            )));
        }
        if !status.is_success() {
            let text = format!("model API returned {status}: {said}");
            return Err(if status.as_u16() == 429 || status.is_server_error() {
                ModelError::passing(text)
            } else {
                ModelError::lasting(text)
            });
        }

        // A provider that breaks off sometimes sends an error with status 200.
        parse_response(&text).map_err(ModelError::passing)
    }
}

fn parse_response(text: &str) -> Result<Reply, String> {
    let parsed: ChatResponse = serde_json::from_str(text).map_err(|error| {
        format!(
            "unexpected model response ({error}): {}",
            super::truncate(text, 500)
        )
    })?;
    let cost_usd = parsed.usage.and_then(|usage| usage.cost);
    let choice = parsed
        .choices
        .into_iter()
        .next()
        .ok_or("the model response had no choices")?;
    Ok(Reply {
        message: choice.message.message,
        cost_usd,
        finish_reason: choice.finish_reason,
        refusal: choice.message.refusal,
    })
}

#[cfg(test)]
mod tests {
    use super::{Message, parse_response};

    #[test]
    fn parses_a_tool_call_and_the_cost() {
        let reply = parse_response(
            r#"{"choices":[{"message":{"role":"assistant","content":null,
                "tool_calls":[{"id":"c1","type":"function",
                "function":{"name":"shell","arguments":"{\"command\":\"df -h\"}"}}]}}],
                "usage":{"prompt_tokens":10,"completion_tokens":5,"cost":0.0004}}"#,
        )
        .expect("a valid response should parse");

        let calls = reply.message.tool_calls.expect("one tool call");
        assert_eq!(calls[0].function.name, "shell");
        assert_eq!(reply.cost_usd, Some(0.0004));
    }

    #[test]
    fn parses_a_plain_answer_without_usage() {
        let reply =
            parse_response(r#"{"choices":[{"message":{"role":"assistant","content":"42"}}]}"#)
                .expect("a valid response should parse");
        assert_eq!(reply.message.content.as_deref(), Some("42"));
        assert_eq!(reply.cost_usd, None);
    }

    #[test]
    fn a_reply_without_an_answer_is_a_problem() {
        let reply = |finish: &str, message: &str| {
            let text = format!(
                r#"{{"choices":[{{"finish_reason":{finish},"message":{{"role":"assistant",{message}}}}}]}}"#
            );
            parse_response(&text).expect("a valid response should parse")
        };
        let call =
            r#""content":null,"tool_calls":[{"id":"c","function":{"name":"n","arguments":""}}]"#;
        for (finish, message, says, passing) in [
            (r#""stop""#, r#""content":" \n""#, "empty", true),
            ("null", r#""content":null"#, "empty", true),
            (r#""length""#, r#""tool_calls":[]"#, "length limit", true),
            (r#""content_filter""#, r#""content":"""#, "filter", false),
            (r#""stop""#, r#""refusal":"I cannot""#, "I cannot", false),
            (r#""error""#, r#""content":"The di""#, "broke off", true),
        ] {
            let problem = reply(finish, message).problem(true).expect("a problem");
            assert!(problem.text.contains(says), "{}", problem.text);
            assert_eq!(problem.passing, passing, "{}", problem.text);
        }
        assert_eq!(reply(r#""tool_calls""#, call).problem(true), None);
        assert!(reply(r#""tool_calls""#, call).problem(false).is_some());

        let whole = reply(r#""stop""#, r#""content":"42""#);
        assert_eq!((whole.problem(true), whole.cut_off()), (None, None));
        let half = reply(r#""length""#, r#""content":"4""#);
        assert_eq!(half.problem(true), None);
        assert!(half.cut_off().expect("cut off").contains("length limit"));
        // Half a tool call comes back to the model as an error.
        assert_eq!(reply(r#""length""#, call).cut_off(), None);
    }

    #[test]
    fn no_choices_is_an_error() {
        assert!(parse_response(r#"{"choices":[]}"#).is_err());
    }

    #[test]
    fn tool_results_serialize_with_their_call_id() {
        let json = serde_json::to_string(&Message::tool_result("c1", "ok")).expect("serializes");
        assert_eq!(
            json,
            r#"{"role":"tool","content":"ok","tool_call_id":"c1"}"#
        );
    }
}
