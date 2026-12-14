//! The tools `wiff mcp` offers: the agent-facing counterparts of the review
//! commands, sharing their logic.
//!
//! Each tool takes a JSON object whose schema is derived from its input type
//! and answers with text, the same text the matching command prints where there
//! is one. Every write is attributed to an agent under its configured name, so
//! an agent's comments never pass for the reviewer's and its own changes never
//! wake it through `comments_changed`.
//!
//! A tool that fails reports the failure as a tool error the agent reads, not
//! as a protocol error, so a wrong comment number or an unknown file is
//! something the agent can correct and retry.

use std::path::PathBuf;

use rmcp::ErrorData;
use rmcp::handler::server::common::schema_for_type;
use rmcp::model::{CallToolRequestParams, CallToolResult, ContentBlock, Tool, ToolAnnotations};
use rmcp::schemars::JsonSchema;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use wiff_core::ProjectIdentity;
use wiff_core::record::{Author, Disposition};
use wiff_core::review::ReviewState;
use wiff_diff::Side;

use super::Server;
use crate::command::comment::{self, NewTarget, parse_line_range};
use crate::command::new::{self, Opened, Source};
use crate::command::{
    DiffSelection, description, explore, resolve_author, resolve_session, session,
};
use crate::render::{Format, render, render_list};

/// The tools, as `tools/list` describes them.
pub(super) fn list() -> Vec<Tool> {
    vec![
        tool::<RenderInput>(
            "render",
            "Read the review: its description, verdicts, and every comment grouped by file, \
             each led by its number (#N) with its author, location, resolved or outdated state, \
             body, and a snippet of the surrounding code. Start here, and use the numbers to \
             act on comments.",
            ReadOnly,
        ),
        tool::<SessionInput>(
            "comment_list",
            "List the review's comments compactly, one per line with number, status, and \
             location, without bodies or code.",
            ReadOnly,
        ),
        tool::<CommentAddInput>(
            "comment_add",
            "Add a comment: on a line or line range of a file (`file` with `line`), on a whole \
             file (`file` alone), on the review overall (`review`), or as a reply in a comment's \
             thread (`reply_to`). On an explore review, commenting on a file not yet under \
             review adds it first.",
            Writes,
        ),
        tool::<CommentEditInput>(
            "comment_edit",
            "Rewrite the body of one of your own comments.",
            Writes,
        ),
        tool::<CommentResolveInput>(
            "comment_resolve",
            "Mark a comment resolved once it is addressed, or reopen it with `reopen`.",
            Writes,
        ),
        tool::<CommentVerdictInput>(
            "comment_verdict",
            "Set or clear the verdict on one of your own comments.",
            Writes,
        ),
        tool::<CommentRefInput>(
            "comment_rm",
            "Withdraw one of your own comments.",
            Destructive,
        ),
        tool::<SessionInput>(
            "description_show",
            "Show the review's description: a title line and an optional body, like a commit \
             message.",
            ReadOnly,
        ),
        tool::<DescriptionSetInput>(
            "description_set",
            "Set the review's description, replacing any previous one.",
            Writes,
        ),
        tool::<SessionListInput>(
            "session_list",
            "List this project's review sessions with their ids, marking the active one that \
             every tool acts on when no `session` is given.",
            ReadOnly,
        ),
        tool::<ReviewOpenInput>(
            "review_open",
            "Open a review of the current changes, or an empty explore review of existing code \
             (`explore`). A change review is idempotent: it reuses the session for the same \
             range, refreshing it when the working copy has moved on, and creates one only \
             when none exists. Only for opening reviews yourself; normally the human opens them.",
            Writes,
        ),
        tool::<ExploreAddInput>(
            "explore_add",
            "Bring files into an explore review, each captured at its current state. Files \
             already under review are left alone.",
            Writes,
        ),
    ]
}

/// What a tool does to the review, for the hints a host shows or acts on.
#[derive(Clone, Copy)]
enum Effect {
    /// Only reads.
    ReadOnly,
    /// Appends to the review.
    Writes,
    /// Withdraws something from the review.
    Destructive,
}

use Effect::{Destructive, ReadOnly, Writes};

/// A tool named `name` taking input `T`, described by `description`.
fn tool<T: JsonSchema + 'static>(
    name: &'static str,
    description: &'static str,
    effect: Effect,
) -> Tool {
    let annotations = ToolAnnotations::new()
        .read_only(matches!(effect, ReadOnly))
        .destructive(matches!(effect, Destructive))
        .open_world(false);
    Tool::new(name, description, schema_for_type::<T>()).with_annotations(annotations)
}

/// Run the tool `request` names on behalf of an agent.
pub(super) async fn call(
    server: &Server,
    request: CallToolRequestParams,
) -> Result<CallToolResult, ErrorData> {
    let arguments = Value::Object(request.arguments.unwrap_or_default());
    let outcome = match request.name.as_ref() {
        "render" => run(arguments, |input: RenderInput| {
            let state = ReviewState::load(&server.session(input.session)?)?;
            render(&state, input.format.unwrap_or_default().into())
        }),
        "comment_list" => run(arguments, |input: SessionInput| {
            Ok(render_list(&ReviewState::load(
                &server.session(input.session)?,
            )?))
        }),
        "comment_add" => run(arguments, |input: CommentAddInput| {
            let path = server.session(input.session.clone())?;
            let target = input.target()?;
            let added = comment::add(
                &path,
                target,
                input.body,
                input.verdict.and_then(VerdictInput::into_disposition),
                agent()?,
            )?;
            Ok(match added.number {
                Some(number) => format!("added comment {number} ({})", added.id),
                None => format!("added comment {}", added.id),
            })
        }),
        "comment_edit" => run(arguments, |input: CommentEditInput| {
            let path = server.session(input.session)?;
            let comment = comment::edit(&path, &input.comment, input.body, agent()?)?;
            Ok(format!("edited comment {}", comment.handle()))
        }),
        "comment_resolve" => run(arguments, |input: CommentResolveInput| {
            let path = server.session(input.session)?;
            let comment = comment::resolve(&path, &input.comment, !input.reopen, agent()?)?;
            let verb = if input.reopen { "reopened" } else { "resolved" };
            Ok(format!("{verb} comment {}", comment.handle()))
        }),
        "comment_verdict" => run(arguments, |input: CommentVerdictInput| {
            let path = server.session(input.session)?;
            let disposition = input.verdict.into_disposition();
            let comment = comment::verdict(&path, &input.comment, disposition, agent()?)?;
            Ok(match disposition {
                Some(disposition) => {
                    format!(
                        "set comment {} to {}",
                        comment.handle(),
                        disposition.as_str()
                    )
                }
                None => format!("cleared the verdict on comment {}", comment.handle()),
            })
        }),
        "comment_rm" => run(arguments, |input: CommentRefInput| {
            let path = server.session(input.session)?;
            let comment = comment::withdraw(&path, &input.comment, agent()?)?;
            Ok(format!("withdrew comment {}", comment.handle()))
        }),
        "description_show" => run(arguments, |input: SessionInput| {
            let current = description::current(&server.session(input.session)?)?;
            Ok(current.unwrap_or_else(|| "(no description)".to_string()))
        }),
        "description_set" => run(arguments, |input: DescriptionSetInput| {
            description::set(&server.session(input.session)?, &input.message, agent()?)?;
            Ok("set the description".to_string())
        }),
        "session_list" => run(arguments, |input: SessionListInput| {
            session::listing(input.all, server.forced_project.as_deref())
        }),
        "review_open" => match parse::<ReviewOpenInput>(arguments) {
            Ok(input) => finish(server.open(input).await),
            Err(error) => finish(Err(error)),
        },
        "explore_add" => run(arguments, |input: ExploreAddInput| {
            let path = server.session(input.session)?;
            Ok(match explore::add_files(&path, &input.paths, agent()?)? {
                Some(widened) => {
                    let plural = if widened.files == 1 { "" } else { "s" };
                    format!(
                        "captured v{}; {} file{plural} under review",
                        widened.version, widened.files
                    )
                }
                None => "no change; those files are already under review".to_string(),
            })
        }),
        other => {
            return Err(ErrorData::invalid_params(
                format!("unknown tool {other}"),
                None,
            ));
        }
    };
    Ok(outcome)
}

/// Parse `arguments` as `T` and run `action` on it, reporting a failure at
/// either step as a tool error.
fn run<T: DeserializeOwned>(
    arguments: Value,
    action: impl FnOnce(T) -> anyhow::Result<String>,
) -> CallToolResult {
    finish(parse(arguments).and_then(action))
}

/// Parse a tool's `arguments` as its input type.
fn parse<T: DeserializeOwned>(arguments: Value) -> anyhow::Result<T> {
    serde_json::from_value(arguments).map_err(|e| anyhow::anyhow!("invalid arguments: {e}"))
}

/// The tool result for `outcome`: its text, or the error chain as a tool error.
fn finish(outcome: anyhow::Result<String>) -> CallToolResult {
    match outcome {
        Ok(text) => CallToolResult::success(vec![ContentBlock::text(text)]),
        Err(error) => CallToolResult::error(vec![ContentBlock::text(format!("{error:#}"))]),
    }
}

/// The author every write is attributed to: an agent, under the configured
/// agent name.
fn agent() -> anyhow::Result<Author> {
    resolve_author(true, None)
}

impl Server {
    /// The session file a tool acts on: the one named by `session`, else the
    /// project's active session.
    fn session(&self, session: Option<String>) -> anyhow::Result<PathBuf> {
        resolve_session(session.as_deref(), self.forced_project.as_deref())
    }

    /// Open the review `input` asks for and describe what happened.
    async fn open(&self, input: ReviewOpenInput) -> anyhow::Result<String> {
        let cwd = std::env::current_dir()?;
        let identity = ProjectIdentity::for_dir_or_forced(&cwd, self.forced_project.as_deref())?;
        let config = wiff_config::Config::load()?;
        let source = if input.explore {
            Source::Explore
        } else {
            Source::Repository {
                selection: match input.change {
                    Some(change) => DiffSelection::Change(change),
                    None if input.staged => DiffSelection::Staged,
                    None => DiffSelection::WorkingCopy,
                },
                base: new::base_ruleset(input.base.as_deref(), input.from_base, &config)?,
            }
        };
        let author = agent()?;
        let description = input.description.map(|text| {
            (
                author.clone(),
                wiff_core::record::Description::from_message(&text),
            )
        });
        // An explore review is always a fresh one; a change review reuses the
        // session for the same range.
        let reuse = (!input.explore).then_some(author);
        let (opened, _) = new::open(&identity, &cwd, source, description, reuse).await?;
        Ok(match opened {
            // Without a `session`, the tools act on the session for the
            // checked-out branch, which an explore review never is.
            Opened::Created(id) if input.explore => format!(
                "created explore session {id}; pass `session: \"{id}\"` to the other tools \
                 to act on it, since without one they act on the review of the checked-out \
                 branch"
            ),
            Opened::Created(id) => format!("created session {id}"),
            Opened::Unchanged(id) => format!("session {id} already describes the current state"),
            Opened::Refreshed(id, outcome) => format!(
                "refreshed session {id}: captured v{}; rebased {} exact, {} shifted, {} moved, \
                 {} outdated",
                outcome.version,
                outcome.exact,
                outcome.approximate,
                outcome.relocated,
                outcome.outdated
            ),
        })
    }
}

/// Input naming only the session to act on.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(deny_unknown_fields)]
struct SessionInput {
    /// The session id or a unique prefix of it. Defaults to the project's
    /// active session.
    #[serde(default)]
    session: Option<String>,
}

/// Input for `render`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(deny_unknown_fields)]
struct RenderInput {
    /// The session id or a unique prefix of it. Defaults to the project's
    /// active session.
    #[serde(default)]
    session: Option<String>,
    /// `markdown` to read (the default), or `json` for the folded state, where
    /// each comment's `updated_seq` orders changes.
    #[serde(default)]
    format: Option<FormatInput>,
}

/// A render format.
#[derive(Debug, Default, Clone, Copy, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(rename_all = "snake_case")]
enum FormatInput {
    #[default]
    Markdown,
    Json,
}

impl From<FormatInput> for Format {
    fn from(format: FormatInput) -> Self {
        match format {
            FormatInput::Markdown => Format::Markdown,
            FormatInput::Json => Format::Json,
        }
    }
}

/// Input for `comment_add`. Give exactly one target: `file` (optionally with
/// `line` and `side`), `review`, or `reply_to`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(deny_unknown_fields)]
struct CommentAddInput {
    /// The comment body, in markdown.
    body: String,
    /// The file to comment on, relative to the repository root. Without `line`
    /// the comment covers the whole file.
    #[serde(default)]
    file: Option<String>,
    /// A 1-based line `N` or inclusive range `N-M` within `file`.
    #[serde(default)]
    line: Option<String>,
    /// Which side of the diff `line` refers to: `after`, the post-change
    /// content (the default), or `before`, the pre-change content.
    #[serde(default)]
    side: Option<SideInput>,
    /// Comment on the review overall rather than a file or line.
    #[serde(default)]
    review: bool,
    /// Reply to an existing comment, named by its number (`3` or `#3`) or ULID.
    /// A reply takes its place from the comment it answers.
    #[serde(default)]
    reply_to: Option<String>,
    /// Record a verdict with the comment. Without one it is a neutral remark.
    #[serde(default)]
    verdict: Option<VerdictInput>,
    /// The session id or a unique prefix of it. Defaults to the project's
    /// active session.
    #[serde(default)]
    session: Option<String>,
}

impl CommentAddInput {
    /// The one target the input names.
    fn target(&self) -> anyhow::Result<NewTarget> {
        let named = [self.file.is_some(), self.review, self.reply_to.is_some()]
            .into_iter()
            .filter(|named| *named)
            .count();
        if named != 1 {
            anyhow::bail!("give exactly one target: `file`, `review`, or `reply_to`");
        }
        if self.line.is_some() && self.file.is_none() {
            anyhow::bail!("`line` needs a `file`");
        }
        if self.review {
            return Ok(NewTarget::Review);
        }
        if let Some(reference) = &self.reply_to {
            return Ok(NewTarget::Reply(reference.clone()));
        }
        let file = self.file.clone().unwrap_or_default();
        let lines = self.line.as_deref().map(parse_line_range).transpose()?;
        Ok(NewTarget::File {
            file,
            lines,
            side: self.side.unwrap_or_default().into(),
        })
    }
}

/// A side of the diff.
#[derive(Debug, Default, Clone, Copy, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(rename_all = "snake_case")]
enum SideInput {
    Before,
    #[default]
    After,
}

impl From<SideInput> for Side {
    fn from(side: SideInput) -> Self {
        match side {
            SideInput::Before => Side::Before,
            SideInput::After => Side::After,
        }
    }
}

/// A verdict: sign off, ask for changes, or `none` for a neutral remark.
#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(rename_all = "snake_case")]
enum VerdictInput {
    Approve,
    RequestChanges,
    None,
}

impl VerdictInput {
    /// The disposition this verdict sets, or `None` for a neutral remark.
    fn into_disposition(self) -> Option<Disposition> {
        match self {
            VerdictInput::Approve => Some(Disposition::Approve),
            VerdictInput::RequestChanges => Some(Disposition::RequestChanges),
            VerdictInput::None => Option::None,
        }
    }
}

/// Input naming one comment.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(deny_unknown_fields)]
struct CommentRefInput {
    /// The comment, by its number (`3` or `#3`) or ULID.
    comment: String,
    /// The session id or a unique prefix of it. Defaults to the project's
    /// active session.
    #[serde(default)]
    session: Option<String>,
}

/// Input for `comment_edit`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(deny_unknown_fields)]
struct CommentEditInput {
    /// The comment, by its number (`3` or `#3`) or ULID.
    comment: String,
    /// The new body, in markdown.
    body: String,
    /// The session id or a unique prefix of it. Defaults to the project's
    /// active session.
    #[serde(default)]
    session: Option<String>,
}

/// Input for `comment_resolve`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(deny_unknown_fields)]
struct CommentResolveInput {
    /// The comment, by its number (`3` or `#3`) or ULID.
    comment: String,
    /// Reopen the comment instead of resolving it.
    #[serde(default)]
    reopen: bool,
    /// The session id or a unique prefix of it. Defaults to the project's
    /// active session.
    #[serde(default)]
    session: Option<String>,
}

/// Input for `comment_verdict`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(deny_unknown_fields)]
struct CommentVerdictInput {
    /// The comment, by its number (`3` or `#3`) or ULID.
    comment: String,
    /// The verdict, or `none` to return the comment to a neutral remark.
    verdict: VerdictInput,
    /// The session id or a unique prefix of it. Defaults to the project's
    /// active session.
    #[serde(default)]
    session: Option<String>,
}

/// Input for `description_set`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(deny_unknown_fields)]
struct DescriptionSetInput {
    /// The description, shaped like a commit message: a title line, then
    /// optionally a blank line and a body.
    message: String,
    /// The session id or a unique prefix of it. Defaults to the project's
    /// active session.
    #[serde(default)]
    session: Option<String>,
}

/// Input for `session_list`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(deny_unknown_fields)]
struct SessionListInput {
    /// List the sessions of every project rather than just this one.
    #[serde(default)]
    all: bool,
}

/// Input for `review_open`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(deny_unknown_fields)]
struct ReviewOpenInput {
    /// Open an empty review over existing code instead of a change, then bring
    /// files in with `explore_add` or by commenting on them.
    #[serde(default)]
    explore: bool,
    /// Review a branch, change, or revision against its first parent instead
    /// of the uncommitted working tree.
    #[serde(default)]
    change: Option<String>,
    /// Review the staged index instead of the working tree.
    #[serde(default)]
    staged: bool,
    /// Review the whole branch back to its fork point, taking the base from the
    /// configured base rules.
    #[serde(default)]
    from_base: bool,
    /// Review against an explicit base ruleset, such as `empty` for the whole
    /// history.
    #[serde(default)]
    base: Option<String>,
    /// An initial description for a newly created review, shaped like a commit
    /// message. Ignored when an existing review is reused.
    #[serde(default)]
    description: Option<String>,
}

/// Input for `explore_add`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(deny_unknown_fields)]
struct ExploreAddInput {
    /// The files to add, relative to the repository root.
    paths: Vec<String>,
    /// The session id or a unique prefix of it. Defaults to the project's
    /// active session.
    #[serde(default)]
    session: Option<String>,
}

#[cfg(test)]
mod tests {
    use rmcp::model::CallToolRequestParams;
    use serde_json::{Value, json};
    use wiff_diff::{LineNo, Side};

    use super::{CommentAddInput, NewTarget, Server, call, list};

    fn line(n: u32) -> LineNo {
        LineNo::new(n).unwrap()
    }

    #[test]
    fn a_comment_takes_exactly_one_target() {
        let target = |arguments: Value| {
            let input: CommentAddInput = serde_json::from_value(arguments).unwrap();
            input.target().map_err(|e| e.to_string())
        };
        wince::assert_eq!(
            [
                target(json!({ "body": "b", "review": true })),
                target(json!({ "body": "b", "reply_to": "#3" })),
                target(json!({ "body": "b", "file": "src/lib.rs" })),
                target(
                    json!({ "body": "b", "file": "src/lib.rs", "line": "4-6", "side": "before" })
                ),
                target(json!({ "body": "b" })),
                target(json!({ "body": "b", "review": true, "reply_to": "3" })),
                target(json!({ "body": "b", "line": "4" })),
                target(json!({ "body": "b", "file": "src/lib.rs", "line": "6-4" })),
            ],
            [
                Ok(NewTarget::Review),
                Ok(NewTarget::Reply("#3".to_string())),
                Ok(NewTarget::File {
                    file: "src/lib.rs".to_string(),
                    lines: None,
                    side: Side::After,
                }),
                Ok(NewTarget::File {
                    file: "src/lib.rs".to_string(),
                    lines: Some((line(4), line(6))),
                    side: Side::Before,
                }),
                Err("give exactly one target: `file`, `review`, or `reply_to`".to_string()),
                Err("give exactly one target: `file`, `review`, or `reply_to`".to_string()),
                Err("give exactly one target: `file`, `review`, or `reply_to`".to_string()),
                Err("line range 6-4 ends before it starts".to_string()),
            ]
        );
    }

    #[test]
    fn the_tools_agents_see() {
        // One line per tool: its name, whether it only reads or withdraws
        // something, and its arguments, required ones starred. This is the
        // contract an agent works against, so it is pinned whole; the
        // descriptions live beside each tool and input field.
        let summary: String = list()
            .iter()
            .map(|tool| {
                let annotations = tool.annotations.as_ref().unwrap();
                let hint = match (annotations.read_only_hint, annotations.destructive_hint) {
                    (Some(true), _) => "reads",
                    (_, Some(true)) => "withdraws",
                    _ => "writes",
                };
                let schema = &tool.input_schema;
                let required: Vec<&str> = schema
                    .get("required")
                    .and_then(Value::as_array)
                    .map(|names| names.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                let arguments: Vec<String> = schema
                    .get("properties")
                    .and_then(Value::as_object)
                    .map(|properties| {
                        properties
                            .keys()
                            .map(|name| {
                                let star = if required.contains(&name.as_str()) {
                                    "*"
                                } else {
                                    ""
                                };
                                format!("{name}{star}")
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                format!("{} [{hint}] {}\n", tool.name, arguments.join(" "))
            })
            .collect();
        #[rustfmt::skip]
        wince::snapshot_str!(
            summary,
            "render [reads] format session\n",
            "comment_list [reads] session\n",
            "comment_add [writes] body* file line reply_to review session side verdict\n",
            "comment_edit [writes] body* comment* session\n",
            "comment_resolve [writes] comment* reopen session\n",
            "comment_verdict [writes] comment* session verdict*\n",
            "comment_rm [withdraws] comment* session\n",
            "description_show [reads] session\n",
            "description_set [writes] message* session\n",
            "session_list [reads] all\n",
            "review_open [writes] base change description explore from_base staged\n",
            "explore_add [writes] paths* session\n",
        );
    }

    #[tokio::test]
    async fn every_listed_tool_is_dispatched() {
        // Calling each listed tool with an argument none of them takes must
        // reach that tool's own input parsing and come back as a tool error
        // naming the arguments it does take, not as the protocol error an
        // unknown tool name gets.
        let server = Server {
            project: "demo".to_string(),
            forced_project: Some("demo".to_string()),
            skills: None,
        };
        let mut outcomes = String::new();
        for tool in list() {
            let mut arguments = serde_json::Map::new();
            arguments.insert("not_an_argument".to_string(), json!(true));
            let request = CallToolRequestParams::new(tool.name.clone()).with_arguments(arguments);
            let outcome = match call(&server, request).await {
                Ok(result) => {
                    let text: Vec<String> = result
                        .content
                        .iter()
                        .filter_map(|block| block.as_text().map(|text| text.text.clone()))
                        .collect();
                    let kind = if result.is_error == Some(true) {
                        "tool error"
                    } else {
                        "ok"
                    };
                    format!("{kind}: {}", text.join(" "))
                }
                Err(error) => format!("protocol error: {}", error.message),
            };
            outcomes.push_str(&format!("{}: {outcome}\n", tool.name));
        }
        #[rustfmt::skip]
        wince::snapshot_str!(
            outcomes,
            "render: tool error: invalid arguments: unknown field `not_an_argument`, expected `session` or `format`\n",
            "comment_list: tool error: invalid arguments: unknown field `not_an_argument`, expected `session`\n",
            "comment_add: tool error: invalid arguments: unknown field `not_an_argument`, expected one of `body`, `file`, `line`, `side`, `review`, `reply_to`, `verdict`, `session`\n",
            "comment_edit: tool error: invalid arguments: unknown field `not_an_argument`, expected one of `comment`, `body`, `session`\n",
            "comment_resolve: tool error: invalid arguments: unknown field `not_an_argument`, expected one of `comment`, `reopen`, `session`\n",
            "comment_verdict: tool error: invalid arguments: unknown field `not_an_argument`, expected one of `comment`, `verdict`, `session`\n",
            "comment_rm: tool error: invalid arguments: unknown field `not_an_argument`, expected `comment` or `session`\n",
            "description_show: tool error: invalid arguments: unknown field `not_an_argument`, expected `session`\n",
            "description_set: tool error: invalid arguments: unknown field `not_an_argument`, expected `message` or `session`\n",
            "session_list: tool error: invalid arguments: unknown field `not_an_argument`, expected `all`\n",
            "review_open: tool error: invalid arguments: unknown field `not_an_argument`, expected one of `explore`, `change`, `staged`, `from_base`, `base`, `description`\n",
            "explore_add: tool error: invalid arguments: unknown field `not_an_argument`, expected `paths` or `session`\n",
        );
    }
}
