use std::path::Path;

use futures::FutureExt;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use serde_json::Value;

use super::message::{Message, ToolCall};

#[derive(Clone)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

pub struct ChatRequest {
    pub model: String,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    /// Provider-specific fields merged into the request body as-is.
    pub extra: Option<Value>,
}

#[derive(Debug)]
pub enum LlmEvent {
    TextDelta(String),
    ReasoningDelta(String),
    Done {
        tool_calls: Vec<ToolCall>,
        /// Exact prompt size as counted by the server, if it reports usage.
        prompt_tokens: Option<u32>,
        completion_tokens: Option<u32>,
        reasoning_tokens: Option<u32>,
        /// Prompt tokens served from the server's prefix cache.
        cached_tokens: Option<u32>,
        /// Output stopped at the max_tokens limit rather than naturally.
        truncated: bool,
    },
    /// The request failed transiently and is sent again after `delay`; anything streamed so far
    /// is void, a fresh response follows.
    Retry {
        /// Short, for a one-line notice: a status code or `network error`.
        reason: String,
        delay: std::time::Duration,
    },
}

/// Returned (via `anyhow`) when the server rejects a prompt as too large.
#[derive(Debug)]
pub struct ContextOverflow {
    pub prompt_tokens: u32,
    pub context_window: u32,
}

impl std::fmt::Display for ContextOverflow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "request exceeds context window (prompt {} tokens, window {} tokens)",
            self.prompt_tokens, self.context_window
        )
    }
}

impl std::error::Error for ContextOverflow {}

/// A model as reported by the server's model list; fields the server does not report are `None`.
#[derive(Debug, Clone)]
pub struct RemoteModel {
    pub id: String,
    pub name: Option<String>,
    /// Reported as `max_model_len` or `context_length`.
    pub context_window: Option<u32>,
}

pub trait LlmProvider: Send + Sync {
    fn stream(&self, req: ChatRequest) -> BoxStream<'static, anyhow::Result<LlmEvent>>;
    /// Context size the server is actually running with, if it exposes one.
    fn context_window(&self, _model: &str) -> BoxFuture<'static, Option<u32>> {
        async { None }.boxed()
    }
    /// The models the server offers, if its API lists them.
    fn list_models(&self) -> BoxFuture<'static, Vec<RemoteModel>> {
        async { Vec::new() }.boxed()
    }
    /// The `reasoning_effort` values the server's chat template accepts, if it reports them.
    fn reasoning_effort_levels(&self) -> BoxFuture<'static, Option<Vec<String>>> {
        async { None }.boxed()
    }
}

pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    /// MCP address before adapting the name for a provider's function namespace.
    fn mcp_address(&self) -> Option<(&str, &str)> {
        None
    }
    /// Tools that change the filesystem: hidden from read-only runs, asked about in `/plan` turns.
    fn mutating(&self) -> bool;
    /// Whether this call waits for the user's approval in the TUI.
    fn needs_approval(&self, _args: &Value) -> bool {
        false
    }
    fn run(&self, args: Value, root: &Path) -> BoxFuture<'static, anyhow::Result<String>>;
}
