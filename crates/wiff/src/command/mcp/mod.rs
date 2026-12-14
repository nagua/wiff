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
//! - **A skill**, `review`, served over the MCP Skills extension: how to review
//!   and answer comments with these tools. A host lists only its name and
//!   description and loads the rest when the agent uses it. Its text is built
//!   into the binary and written to the data directory at startup, where rmcp's
//!   skill catalog serves it with the digests the extension requires.
//!
//! The server sends no instructions: a host adds them to the system prompt of
//! every conversation, while tool and event descriptions are only read when
//! they are used.

mod events;
mod tools;

use std::path::Path;

use anyhow::Context;
use clap::Args;
use rmcp::handler::server::skill_catalog::SkillCatalog;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CustomRequest, CustomResult, GetSkillRequestParams,
    GetSkillResult, ListResourcesResult, ListSkillsResult, ListToolsResult, PaginatedRequestParams,
    ReadResourceRequestParams, ReadResourceResponse, ServerCapabilities, ServerConfig,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler, ServiceExt};
use serde_json::Map;
use wiff_core::ProjectIdentity;
use wiff_core::session::data_dir;

use super::skill::write_if_changed;

/// The skill this server offers, built into the binary.
const SKILL: &str = include_str!("skill/SKILL.md");

/// The skill's name, which is also its directory under the catalog root and so
/// the last segment of its `skill://` URI, as the Skills extension requires.
const SKILL_NAME: &str = "review";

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
        // A skill that cannot be written or loaded costs the agent its guide,
        // not the tools and the event, so the server runs on without it.
        let skills = data_dir()
            .map_err(anyhow::Error::from)
            .and_then(|base| load_skills(&base.join("mcp-skills")))
            .inspect_err(|e| tracing::warn!("serving no skill: {e:#}"))
            .ok();
        let server = Server {
            project: identity.canonical,
            forced_project: self.project,
            skills,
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
    /// The skills served, absent when they could not be written or loaded.
    skills: Option<SkillCatalog>,
}

/// Write the built-in skill under `root` and load the catalog of it. The file
/// is replaced atomically and only when it changed, so servers starting side by
/// side never read a partial skill.
fn load_skills(root: &Path) -> anyhow::Result<SkillCatalog> {
    write_if_changed(&root.join(SKILL_NAME).join("SKILL.md"), SKILL)?;
    SkillCatalog::from_dir(root)
        .with_context(|| format!("could not load the skills in {}", root.display()))
}

impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        let capabilities = ServerCapabilities::builder().enable_tools();
        let mut capabilities = if self.skills.is_some() {
            capabilities.enable_resources().enable_skills().build()
        } else {
            capabilities.build()
        };
        capabilities
            .extensions
            .get_or_insert_with(Default::default)
            .insert(events::EVENTS_EXTENSION.to_string(), Map::new());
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

    async fn list_skills(
        &self,
        _request: Option<PaginatedRequestParams>,
        _ctx: RequestContext<RoleServer>,
    ) -> Result<ListSkillsResult, ErrorData> {
        Ok(self.catalog()?.list_skills())
    }

    async fn get_skill(
        &self,
        request: GetSkillRequestParams,
        _ctx: RequestContext<RoleServer>,
    ) -> Result<GetSkillResult, ErrorData> {
        self.catalog()?.get_skill(&request.uri)
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _ctx: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        Ok(ListResourcesResult::with_all_items(
            self.catalog()?.resources(),
        ))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _ctx: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        self.catalog()?
            .read_resource(&request.uri)
            .map(Into::into)
            .ok_or_else(|| ErrorData::resource_not_found(request.uri, None))
    }
}

impl Server {
    /// The skill catalog, or the error a request for skills gets when the
    /// server could not load it and so never advertised it.
    fn catalog(&self) -> Result<&SkillCatalog, ErrorData> {
        self.skills
            .as_ref()
            .ok_or_else(|| ErrorData::invalid_params("this server serves no skills", None))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{SKILL, load_skills};

    #[test]
    fn the_built_in_skill_is_served_whole_under_its_name() {
        // The host shows the agent the name and description before loading,
        // and checks the file it reads against the listed size and digest.
        let root = tempfile::tempdir().unwrap();
        let catalog = load_skills(root.path()).unwrap();
        let listed = serde_json::to_value(catalog.list_skills()).unwrap();
        let skills = listed["skills"].as_array().unwrap();
        let summary: Vec<Value> = skills
            .iter()
            .map(|skill| {
                json!({
                    "uri": skill["uri"],
                    "name": skill["frontmatter"]["name"],
                    "description": skill["frontmatter"]["description"],
                    "files": skill["resources"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|file| json!({ "uri": file["uri"], "size": file["size"] }))
                        .collect::<Vec<_>>(),
                })
            })
            .collect();
        wince::assert_eq!(
            summary,
            vec![json!({
                "uri": "skill://review/SKILL.md",
                "name": "review",
                "description": "Review code and answer review comments in wiff through the wiff \
                    MCP tools. Use when asked to review a change in wiff, to read or address the \
                    comments in a wiff review, or when a wiff `comments_changed` event arrives.",
                "files": [{ "uri": "skill://review/SKILL.md", "size": SKILL.len() }],
            })]
        );
        let read = catalog.read_resource("skill://review/SKILL.md").unwrap();
        let read = serde_json::to_value(read).unwrap();
        wince::assert_eq!(read["contents"][0]["text"].as_str(), Some(SKILL));
    }
}
