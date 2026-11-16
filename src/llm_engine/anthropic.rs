use super::{
    call_tool, no_tool_calls, notify, post_json, ExecuteFuture, LLMEngine, ModelExecutionStatus, PartialCallback, ServerSentEvents, StatusCallback, Tool,
    ToolCallback,
};
use crate::cancellation::{with_cancellation, GhostwriterCancellation};
use crate::util::{option_or_env, option_or_env_fallback, OptionMap};
use anyhow::{Context, Result};
use log::{debug, info, warn};
use serde::Deserialize;
use serde_json::json;
use serde_json::Value as json;

/// Beta that lets a request name remote MCP servers for Anthropic to call
const MCP_BETA: &str = "mcp-client-2025-11-20";

/// How many times a turn that Anthropic paused (a long run of web searches or MCP calls)
/// is sent back to be carried on
const MAX_CONTINUATIONS: usize = 5;

/// A remote MCP server, as listed in the `mcp_servers` engine option
#[derive(Deserialize)]
struct McpServer {
    name: String,
    url: String,
    token: Option<String>,
    /// The only tools offered to the model; all of the server's tools when absent
    tools: Option<Vec<String>>,
}

/// What to do with a response from the model
#[derive(Debug, PartialEq)]
enum NextStep {
    CallTool {
        name: String,
        input: json,
    },
    /// Anthropic paused the turn; send it back to be carried on
    Continue,
    /// The model finished without calling one of our tools
    NoToolCall,
}

pub struct Anthropic {
    model: String,
    api_key: String,
    base_url: String,
    tools: Vec<Tool>,
    content: Vec<json>,
    web_search: bool,
    thinking: bool,
    thinking_tokens: u32,
    /// Take the response as a stream, so that a tool can be told of its arguments as they arrive
    stream: bool,
    mcp_servers: Vec<McpServer>,
}

/// A tool call as it arrives in a streamed response.
struct StreamedToolCall {
    name: String,
    /// The text so far of the JSON object that its arguments will be
    arguments: String,
    /// Whether more of them has arrived since the tool was last told
    grown: bool,
}

impl Anthropic {
    fn tool_definition_json(tool: &Tool) -> json {
        json!({
            "name": tool.definition["name"],
            "description": tool.definition["description"],
            "input_schema": tool.definition["parameters"],
        })
    }

    fn request_body(&self) -> json {
        let mut tool_definitions = self.tools.iter().map(Self::tool_definition_json).collect::<Vec<_>>();

        if self.web_search {
            tool_definitions.push(json!({
                "type": "web_search_20250305",
                "name": "web_search",
                "max_uses": 5
            }));
        }

        // Every MCP server needs exactly one toolset entry among the tools
        for server in &self.mcp_servers {
            let mut toolset = json!({
                "type": "mcp_toolset",
                "mcp_server_name": server.name,
            });
            if let Some(allowed) = &server.tools {
                toolset["default_config"] = json!({ "enabled": false });
                toolset["configs"] = allowed
                    .iter()
                    .map(|tool| (tool.clone(), json!({ "enabled": true })))
                    .collect::<serde_json::Map<_, _>>()
                    .into();
            }
            tool_definitions.push(toolset);
        }

        let mut body = json!({
            "model": self.model,
            "max_tokens": 10000,
            "messages": [{
                "role": "user",
                "content": self.content
            }],
            "tools": tool_definitions,
            "tool_choice": {
                "type": "auto",
            }
        });

        if self.thinking {
            body["thinking"] = json!({
                "type": "enabled",
                "budget_tokens": self.thinking_tokens
            });
        }

        if !self.mcp_servers.is_empty() {
            body["mcp_servers"] = self
                .mcp_servers
                .iter()
                .map(|server| {
                    let mut entry = json!({ "type": "url", "url": server.url, "name": server.name });
                    if let Some(token) = &server.token {
                        entry["authorization_token"] = token.clone().into();
                    }
                    entry
                })
                .collect::<Vec<_>>()
                .into();
        }

        body
    }

    /// The request for a streamed response. The tools' arguments are asked for as they
    /// are written rather than held back until each is complete and checked, which
    /// means checking them here once they are.
    fn streaming_request_body(&self) -> json {
        let mut body = self.request_body();
        body["stream"] = json!(true);
        for tool in body["tools"].as_array_mut().into_iter().flatten() {
            // Our own tools have a schema; the ones Anthropic runs do not take the setting
            if tool.get("input_schema").is_some() {
                tool["eager_input_streaming"] = json!(true);
            }
        }
        body
    }

    /// The `anthropic-beta` header value the request needs, if any
    fn beta_header(&self) -> Option<&'static str> {
        (!self.mcp_servers.is_empty()).then_some(MCP_BETA)
    }

    /// A copy of a request body that is safe to log: MCP server tokens are hidden
    fn loggable(body: &json) -> json {
        let mut body = body.clone();
        for server in body["mcp_servers"].as_array_mut().into_iter().flatten() {
            if server.get("authorization_token").is_some() {
                server["authorization_token"] = "<hidden>".into();
            }
        }
        body
    }

    /// Read a streamed response, telling tools of their arguments as they arrive.
    /// Returns the name and arguments of the first tool the model called, if it called one.
    async fn read_stream(
        &mut self,
        request: reqwest::RequestBuilder,
        body: &json,
        status_callback: &mut Option<StatusCallback>,
    ) -> Result<Option<(String, json)>> {
        let mut response = request.json(body).send().await?;
        if !response.status().is_success() {
            let status = response.status();
            anyhow::bail!("API Error: {}: {}", status, response.text().await?.trim());
        }

        let mut events = ServerSentEvents::default();
        // The tool calls in the response, by the place of each among its content blocks
        let mut calls: Vec<(u64, StreamedToolCall)> = Vec::new();
        let mut stop_reason = String::new();
        let mut finished = false;
        while let Some(piece) = response.chunk().await? {
            for data in events.push(&piece) {
                let Ok(event) = serde_json::from_str::<json>(&data) else {
                    debug!("Skipping an event that is not JSON: {}", data);
                    continue;
                };
                match event["type"].as_str().unwrap_or("") {
                    "content_block_start" if event["content_block"]["type"] == "tool_use" => {
                        if calls.is_empty() {
                            notify(status_callback, ModelExecutionStatus::ProcessingResponse);
                        }
                        let call = StreamedToolCall {
                            name: event["content_block"]["name"].as_str().unwrap_or_default().to_string(),
                            arguments: String::new(),
                            grown: false,
                        };
                        calls.push((event["index"].as_u64().unwrap_or_default(), call));
                    }
                    "content_block_start" if event["content_block"]["type"] == "mcp_tool_use" => {
                        info!(
                            "MCP tool called: {} on {}",
                            event["content_block"]["name"], event["content_block"]["server_name"]
                        );
                    }
                    "content_block_delta" if event["delta"]["type"] == "input_json_delta" => {
                        if let Some((_, call)) = calls.iter_mut().find(|(index, _)| event["index"].as_u64() == Some(*index)) {
                            call.arguments.push_str(event["delta"]["partial_json"].as_str().unwrap_or_default());
                            call.grown = true;
                        }
                    }
                    "message_delta" => {
                        if let Some(reason) = event["delta"]["stop_reason"].as_str() {
                            stop_reason = reason.to_string();
                        }
                    }
                    "message_stop" => finished = true,
                    "error" => anyhow::bail!("API Error: {}", event["error"]),
                    _ => {}
                }
            }

            // Once for each piece of the stream, however many events it held: a tool that
            // takes its time over what it is told finds the next piece all the longer
            if let Some((_, call)) = calls.first_mut().filter(|(_, call)| call.grown) {
                call.grown = false;
                if let Some(partial) = self.tools.iter_mut().find(|tool| tool.name == call.name).and_then(|tool| tool.partial.as_mut()) {
                    partial(Some(&call.arguments));
                }
            }
        }
        debug!("The response stopped for the reason {:?}", stop_reason);
        anyhow::ensure!(finished, "The response was cut off before it was complete");

        let Some((_, call)) = calls.into_iter().next() else {
            return Ok(None);
        };
        // Arguments streamed as they are written have not been checked: they may have
        // been cut short, or not be JSON at all
        anyhow::ensure!(
            stop_reason != "max_tokens" && stop_reason != "refusal",
            "The model's call to {} was cut short ({})",
            call.name,
            stop_reason
        );
        let arguments = if call.arguments.trim().is_empty() { "{}" } else { call.arguments.as_str() };
        let arguments = serde_json::from_str(arguments).with_context(|| format!("The model's call to {} was not valid JSON", call.name))?;
        Ok(Some((call.name, arguments)))
    }

    /// Send the content to the model, take its response as a stream, and run the tool it calls.
    async fn execute_streaming(&mut self, cancellation: &GhostwriterCancellation, status_callback: &mut Option<StatusCallback>) -> Result<()> {
        let body = self.streaming_request_body();
        debug!("Request: {}", Self::loggable(&body));
        notify(status_callback, ModelExecutionStatus::LlmProcessing);

        let mut request = reqwest::Client::new()
            .post(format!("{}/v1/messages", self.base_url))
            .header("x-api-key", self.api_key.as_str())
            .header("anthropic-version", "2023-06-01");
        if let Some(beta) = self.beta_header() {
            request = request.header("anthropic-beta", beta);
        }
        let called = with_cancellation(self.read_stream(request, &body, status_callback), cancellation).await;

        match called {
            Ok(Some((name, arguments))) => call_tool(&mut self.tools, &name, arguments, status_callback),
            ended_otherwise => {
                // Whatever a tool began on the strength of its arguments so far, it is not going to be run
                for partial in self.tools.iter_mut().filter_map(|tool| tool.partial.as_mut()) {
                    partial(None);
                }
                ended_otherwise?;
                Err(no_tool_calls(status_callback))
            }
        }
    }

    /// Decide what a response asks for: the first of our tools the model calls, or,
    /// if it calls none, whether the turn was only paused
    fn next_step(response: &json) -> NextStep {
        for content_item in response["content"].as_array().into_iter().flatten() {
            match content_item["type"].as_str().unwrap_or("") {
                "tool_use" => {
                    return NextStep::CallTool {
                        name: content_item["name"].as_str().unwrap_or_default().to_string(),
                        input: content_item["input"].clone(),
                    };
                }
                "mcp_tool_use" => info!("MCP tool called: {} on {}", content_item["name"], content_item["server_name"]),
                "mcp_tool_result" if content_item["is_error"].as_bool().unwrap_or(false) => {
                    warn!("MCP tool failed: {}", content_item["content"])
                }
                "thinking" => debug!("Thinking: {}", content_item["thinking"]),
                "text" => debug!("Text: {}", content_item["text"]),
                other => debug!("Content of type {}", other),
            }
        }

        if response["stop_reason"] == "pause_turn" {
            NextStep::Continue
        } else {
            NextStep::NoToolCall
        }
    }
}

impl LLMEngine for Anthropic {
    fn new(options: &OptionMap) -> Result<Self> {
        Ok(Self {
            model: options.get("model").context("No model given")?.to_string(),
            api_key: option_or_env(options, "api_key", "ANTHROPIC_API_KEY")?,
            base_url: option_or_env_fallback(options, "base_url", "ANTHROPIC_BASE_URL", "https://api.anthropic.com"),
            tools: Vec::new(),
            content: Vec::new(),
            web_search: options.get("web_search").is_some_and(|v| v == "true"),
            thinking: options.get("thinking").is_some_and(|v| v == "true"),
            thinking_tokens: options.get("thinking_tokens").and_then(|v| v.parse::<u32>().ok()).unwrap_or(5000),
            stream: options.get("stream").is_some_and(|v| v == "true"),
            mcp_servers: match options.get("mcp_servers") {
                Some(servers) => serde_json::from_str(servers).context("Invalid mcp_servers option")?,
                None => Vec::new(),
            },
        })
    }

    fn watch_tool_arguments(&mut self, name: &str, callback: PartialCallback) {
        if let Some(tool) = self.tools.iter_mut().find(|tool| tool.name == name) {
            tool.partial = Some(callback);
        }
    }

    fn register_tool(&mut self, name: &str, definition: json, callback: ToolCallback) {
        self.tools.push(Tool {
            name: name.to_string(),
            definition,
            callback,
            partial: None,
        });
    }

    fn add_text_content(&mut self, text: &str) {
        self.content.push(json!({
            "type": "text",
            "text": text,
        }));
    }

    fn add_image_content(&mut self, base64_image: &str) {
        self.content.push(json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": "image/png",
                "data": base64_image
            }
        }));
    }

    fn clear_content(&mut self) {
        self.content.clear();
    }

    fn execute<'a>(&'a mut self, cancellation: &'a GhostwriterCancellation, mut status_callback: Option<StatusCallback>) -> ExecuteFuture<'a> {
        Box::pin(async move {
            if self.stream {
                return self.execute_streaming(cancellation, &mut status_callback).await;
            }

            let mut body = self.request_body();

            notify(&mut status_callback, ModelExecutionStatus::LlmProcessing);

            for _ in 0..=MAX_CONTINUATIONS {
                debug!("Request: {}", Self::loggable(&body));

                let mut request = reqwest::Client::new()
                    .post(format!("{}/v1/messages", self.base_url))
                    .header("x-api-key", self.api_key.as_str())
                    .header("anthropic-version", "2023-06-01");
                if let Some(beta) = self.beta_header() {
                    request = request.header("anthropic-beta", beta);
                }
                let response = post_json(request, &body, cancellation).await?;
                debug!("Response: {}", response);

                match Self::next_step(&response) {
                    NextStep::CallTool { name, input } => {
                        notify(&mut status_callback, ModelExecutionStatus::ProcessingResponse);
                        return call_tool(&mut self.tools, &name, input, &mut status_callback);
                    }
                    NextStep::Continue => {
                        // Sending the paused turn back unchanged makes Anthropic carry on with it
                        info!("The model's turn was paused, continuing it");
                        if let Some(messages) = body["messages"].as_array_mut() {
                            messages.push(json!({ "role": "assistant", "content": response["content"] }));
                        }
                    }
                    NextStep::NoToolCall => {
                        warn!("The model stopped without calling a tool (stop_reason: {})", response["stop_reason"]);
                        break;
                    }
                }
            }

            notify(&mut status_callback, ModelExecutionStatus::ProcessingResponse);
            Err(no_tool_calls(&mut status_callback))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine(extra_options: &[(&str, &str)]) -> Anthropic {
        let mut options = OptionMap::new();
        options.insert("model".to_string(), "test-model".to_string());
        options.insert("api_key".to_string(), "test-key".to_string());
        for (key, value) in extra_options {
            options.insert(key.to_string(), value.to_string());
        }
        Anthropic::new(&options).unwrap()
    }

    #[test]
    fn request_body_carries_content_and_tools() {
        let mut engine = engine(&[]);
        engine.register_tool(
            "draw_text",
            json!({"name": "draw_text", "description": "Type text", "parameters": {"type": "object"}}),
            Box::new(|_| {}),
        );
        engine.add_image_content("aW1hZ2U=");
        engine.add_text_content("What is this?");

        let body = engine.request_body();

        assert_eq!(body["model"], "test-model");
        assert_eq!(body["messages"][0]["content"][0]["source"]["data"], "aW1hZ2U=");
        assert_eq!(body["messages"][0]["content"][1]["text"], "What is this?");
        assert_eq!(
            body["tools"],
            json!([{"name": "draw_text", "description": "Type text", "input_schema": {"type": "object"}}])
        );
        assert!(body.get("thinking").is_none());
    }

    #[test]
    fn a_streaming_request_asks_for_our_tools_arguments_as_they_are_written() {
        let mut engine = engine(&[("stream", "true"), ("web_search", "true")]);
        engine.register_tool(
            "draw_svg",
            json!({"name": "draw_svg", "description": "Draw", "parameters": {"type": "object"}}),
            Box::new(|_| {}),
        );

        let body = engine.streaming_request_body();

        assert_eq!(body["stream"], true);
        assert_eq!(body["tools"][0]["eager_input_streaming"], true);
        // The web search tool is run by Anthropic, and does not take the setting
        assert_eq!(body["tools"][1]["name"], "web_search");
        assert!(body["tools"][1].get("eager_input_streaming").is_none());
        // And an ordinary request is as it was
        assert!(engine.request_body().get("stream").is_none());
        assert!(engine.request_body()["tools"][0].get("eager_input_streaming").is_none());
    }

    #[test]
    fn request_body_adds_thinking_and_web_search_when_enabled() {
        let body = engine(&[("thinking", "true"), ("thinking_tokens", "1234"), ("web_search", "true")]).request_body();

        assert_eq!(body["thinking"], json!({"type": "enabled", "budget_tokens": 1234}));
        assert_eq!(body["tools"][0]["name"], "web_search");
    }

    const MCP_SERVERS: &str = r#"[
        {"name": "open", "url": "https://open.example/mcp"},
        {"name": "locked", "url": "https://locked.example/mcp", "token": "secret", "tools": ["search", "read"]}
    ]"#;

    #[test]
    fn request_without_mcp_servers_is_unchanged() {
        let engine = engine(&[]);

        assert!(engine.request_body().get("mcp_servers").is_none());
        assert_eq!(engine.beta_header(), None);
    }

    #[test]
    fn request_lists_each_mcp_server_with_its_toolset() {
        let engine = engine(&[("mcp_servers", MCP_SERVERS)]);
        let body = engine.request_body();

        assert_eq!(
            body["mcp_servers"],
            json!([
                {"type": "url", "url": "https://open.example/mcp", "name": "open"},
                {"type": "url", "url": "https://locked.example/mcp", "name": "locked", "authorization_token": "secret"}
            ])
        );
        assert_eq!(
            body["tools"],
            json!([
                {"type": "mcp_toolset", "mcp_server_name": "open"},
                {
                    "type": "mcp_toolset",
                    "mcp_server_name": "locked",
                    "default_config": {"enabled": false},
                    "configs": {"search": {"enabled": true}, "read": {"enabled": true}}
                }
            ])
        );
        assert_eq!(engine.beta_header(), Some("mcp-client-2025-11-20"));
    }

    #[test]
    fn logged_request_hides_mcp_tokens() {
        let body = engine(&[("mcp_servers", MCP_SERVERS)]).request_body();
        let logged = Anthropic::loggable(&body).to_string();

        assert!(!logged.contains("secret"));
        assert!(logged.contains("https://locked.example/mcp"));
    }

    #[test]
    fn invalid_mcp_servers_option_is_rejected() {
        let mut options = OptionMap::new();
        options.insert("model".to_string(), "test-model".to_string());
        options.insert("api_key".to_string(), "test-key".to_string());
        options.insert("mcp_servers".to_string(), "not json".to_string());

        assert!(Anthropic::new(&options).is_err());
    }

    #[test]
    fn our_tool_is_called_after_the_mcp_calls_before_it() {
        let response = json!({
            "stop_reason": "tool_use",
            "content": [
                {"type": "mcp_tool_use", "id": "mcptoolu_1", "name": "search", "server_name": "open", "input": {}},
                {"type": "mcp_tool_result", "tool_use_id": "mcptoolu_1", "is_error": false, "content": [{"type": "text", "text": "found"}]},
                {"type": "tool_use", "id": "toolu_1", "name": "draw_text", "input": {"text": "found"}}
            ]
        });

        assert_eq!(
            Anthropic::next_step(&response),
            NextStep::CallTool {
                name: "draw_text".to_string(),
                input: json!({"text": "found"})
            }
        );
    }

    #[test]
    fn paused_turn_is_continued_and_a_finished_one_is_not() {
        let paused = json!({"stop_reason": "pause_turn", "content": [{"type": "mcp_tool_use", "name": "search", "server_name": "open"}]});
        let finished = json!({"stop_reason": "end_turn", "content": [{"type": "text", "text": "No drawing needed"}]});

        assert_eq!(Anthropic::next_step(&paused), NextStep::Continue);
        assert_eq!(Anthropic::next_step(&finished), NextStep::NoToolCall);
    }
}
