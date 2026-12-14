//! `wiff mcp`: a stdio MCP server through which an agent works on a review.
//!
//! The server offers two things:
//!
//! - **Tools** that read and annotate a review: the agent-facing counterparts of
//!   `wiff render`, `wiff comment`, `wiff description`, `wiff session list`,
//!   `wiff new`, and `wiff explore add`. They share their logic with those
//!   commands and differ in one way: every write is attributed to an agent, so
//!   an agent cannot forget to say who it is. See [`tools`].
//! - **An event**, `comments_changed`, pushed over the MCP Events extension when
//!   a reviewer's comments change, so an agent host can react to saved comments
//!   instead of waiting to be told. See [`events`].
//!
//! The server sends no instructions: a host adds them to the system prompt of
//! every conversation, while tool and event descriptions are only read when
//! they are used.

mod events;
mod tools;

use anyhow::Context;
use clap::Args;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CustomRequest, CustomResult, ListToolsResult,
    PaginatedRequestParams, ServerCapabilities, ServerConfig, ToolsCapability,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler, ServiceExt};
use serde_json::Map;
use wiff_core::ProjectIdentity;

/// Arguments for `wiff mcp`.
#[derive(Debug, Args)]
pub struct McpArgs {
    /// Force the project bucket name when it cannot be derived from the cwd.
    #[arg(long)]
    project: Option<String>,
}

impl McpArgs {
    /// Serve MCP on stdin and stdout until the client disconnects.
    pub async fn run(self) -> anyhow::Result<()> {
        let cwd = std::env::current_dir().context("could not determine the current directory")?;
        let identity = ProjectIdentity::for_dir_or_forced(&cwd, self.project.as_deref())?;
        let server = Server {
            project: identity.canonical,
            forced_project: self.project,
        };
        let service = server
            .serve(rmcp::transport::stdio())
            .await
            .context("could not start the MCP server")?;
        service.waiting().await.context("the MCP server failed")?;
        Ok(())
    }
}

/// The MCP server: the project it serves, resolved once at startup from the
/// directory the client launched it in.
struct Server {
    /// The project bucket sessions are looked up in, reported in each event.
    project: String,
    /// The project named on the command line, if any, passed on when resolving
    /// a session so it matches what the CLI would pick.
    forced_project: Option<String>,
}

impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        let mut extensions = std::collections::BTreeMap::new();
        extensions.insert(events::EVENTS_EXTENSION.to_string(), Map::new());
        let mut capabilities = ServerCapabilities::default();
        capabilities.extensions = Some(extensions);
        capabilities.tools = Some(ToolsCapability::default());
        // No instructions: a host adds them to the system prompt of every
        // conversation. The tools and the event type describe themselves.
        let mut config = ServerConfig::default();
        config.capabilities = capabilities;
        config.server_info.name = "wiff".to_string();
        config.server_info.version = env!("CARGO_PKG_VERSION").to_string();
        config
    }

    async fn on_custom_request(
        &self,
        request: CustomRequest,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CustomResult, ErrorData> {
        events::handle(self, request, ctx).await
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _ctx: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(tools::list()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        tools::call(self, request).await.map(CallToolResponse::from)
    }
}
