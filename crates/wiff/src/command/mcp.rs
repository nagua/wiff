//! `wiff mcp`: a stdio MCP server that pushes an event when a review's comments
//! change, so an agent host can react to a reviewer's saved comments instead of
//! waiting to be told.
//!
//! The server offers one event type, `comments_changed`, over the MCP Events
//! extension (`io.modelcontextprotocol/events`) in push mode: the client holds
//! an `events/stream` request open per subscription and the server writes
//! `notifications/events/*` messages on stdout while it lasts.
//!
//! A session's log is append-only and a record's `seq` is its position in it,
//! so the log is already a durable, replayable event history. A cursor is the
//! session id and the next `seq` to read, and resuming from one re-reads the log
//! from there; nothing is lost while the client is away.
//!
//! Appends are noticed by polling the file's size and modification time, and a
//! burst of saves is debounced into one event once the log has been quiet for
//! [`QUIET`]. Only comment changes by the subscribed author kinds count, humans
//! by default, so an agent answering through the CLI does not wake itself.

use std::time::Duration;

use anyhow::Context;
use clap::Args;
use rmcp::model::{
    CustomNotification, CustomRequest, CustomResult, ErrorCode, RequestId, ResultType,
    ServerCapabilities, ServerConfig, ServerNotification,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler, ServiceExt};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::time::Instant;
use wiff_core::ProjectIdentity;
use wiff_core::record::{Author, AuthorKind, CommentEventKind, Record, RecordBody};
use wiff_core::review::{CommentState, fold};
use wiff_core::session::{SessionWatcher, id_from_path, read_records};

use super::resolve_session;

/// The Events extension's identifier, advertised in the server capabilities.
const EVENTS_EXTENSION: &str = "io.modelcontextprotocol/events";

/// The one event type this server offers.
const COMMENTS_CHANGED: &str = "comments_changed";

/// How often the session file is checked for appends.
const POLL: Duration = Duration::from_millis(250);

/// How long the log must stay unchanged before a burst of appends is reported,
/// so several saves in quick succession become one event.
const QUIET: Duration = Duration::from_secs(2);

/// The heartbeat interval granted to every stream. On stdio the client detects
/// a dead server by end of file, so the heartbeat only advances its cursor.
const HEARTBEAT: Duration = Duration::from_secs(30);

/// The Events extension's error for an unknown event name.
const NOT_FOUND: i32 = -32023;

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
    /// a subscription's session so it matches what the CLI would pick.
    forced_project: Option<String>,
}

impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        let mut extensions = std::collections::BTreeMap::new();
        extensions.insert(EVENTS_EXTENSION.to_string(), Map::new());
        let mut capabilities = ServerCapabilities::default();
        capabilities.extensions = Some(extensions);
        // No instructions: a host adds them to the system prompt of every
        // conversation, and the server offers no tools that need explaining.
        // The event type describes itself in `events/list`.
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
        match request.method.as_str() {
            "events/list" => Ok(CustomResult::new(list_result())),
            "events/stream" => {
                let params: StreamParams = request
                    .params_as()
                    .map_err(|e| ErrorData::invalid_params(e.to_string(), None))?
                    .ok_or_else(|| ErrorData::invalid_params("missing params", None))?;
                self.stream(params, ctx).await
            }
            other => Err(ErrorData::new(
                ErrorCode::METHOD_NOT_FOUND,
                other.to_string(),
                None,
            )),
        }
    }
}

/// The `events/stream` request parameters this server reads.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StreamParams {
    name: String,
    #[serde(default)]
    arguments: Option<Subscription>,
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    max_age_ms: Option<u64>,
}

/// The subscription arguments of `comments_changed`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Subscription {
    /// The session to watch, by id or unique prefix; the project's active
    /// session when absent.
    #[serde(default)]
    session: Option<String>,
    /// The author kinds whose changes are reported; humans when absent.
    #[serde(default)]
    authors: Option<Vec<AuthorKind>>,
}

/// The `events/list` result. Built by hand, so it carries the `resultType`
/// that protocol revision 2026-07-28 requires on every result and that rmcp
/// only adds to the results it builds itself.
fn list_result() -> Value {
    json!({
        "resultType": ResultType::COMPLETE,
        "events": [event_type()],
    })
}

/// The empty final frame of the push stream whose `events/stream` request had
/// the JSON-RPC id `subscription`, with the `resultType` every result needs.
fn final_frame(subscription: Value) -> Value {
    json!({
        "resultType": ResultType::COMPLETE,
        "_meta": { "io.modelcontextprotocol/subscriptionId": subscription }
    })
}

/// The `comments_changed` event type, as `events/list` describes it.
fn event_type() -> Value {
    json!({
        "name": COMMENTS_CHANGED,
        "title": "Review comments changed",
        "description": "Fires when comments in a wiff review session are created, edited, \
            resolved, reopened, deleted, or given a verdict by the subscribed author kinds \
            (humans by default). Saves in quick succession are combined into one event. \
            The payload names the comments but not their text; read them with `wiff render`.",
        "delivery": ["push"],
        "inputSchema": {
            "type": "object",
            "properties": {
                "session": {
                    "type": "string",
                    "description": "Session id or unique prefix. Defaults to the project's active session."
                },
                "authors": {
                    "type": "array",
                    "items": { "type": "string", "enum": ["human", "agent"] },
                    "description": "Author kinds whose changes fire the event. Defaults to [\"human\"]."
                }
            },
            "additionalProperties": false
        },
        "payloadSchema": {
            "type": "object",
            "properties": {
                "session": { "type": "string" },
                "project": { "type": "string" },
                "fromSeq": { "type": "integer" },
                "toSeq": { "type": "integer" },
                "changes": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "number": { "type": ["integer", "null"] },
                            "id": { "type": "string" },
                            "change": {
                                "type": "string",
                                "enum": ["created", "edited", "resolved", "reopened", "deleted", "verdict"]
                            },
                            "author": { "type": "string" },
                            "authorKind": { "type": "string", "enum": ["human", "agent"] }
                        }
                    }
                },
                "openComments": {
                    "type": "integer",
                    "description": "Threads still open: root comments neither resolved nor withdrawn."
                }
            }
        }
    })
}

impl Server {
    /// Serve one push subscription until the client cancels it or goes away.
    async fn stream(
        &self,
        params: StreamParams,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CustomResult, ErrorData> {
        if params.name != COMMENTS_CHANGED {
            return Err(ErrorData::new(
                ErrorCode(NOT_FOUND),
                format!("unknown event {}", params.name),
                Some(json!({ "kind": "event" })),
            ));
        }
        let subscription = params.arguments.unwrap_or_default();
        let authors = subscription
            .authors
            .unwrap_or_else(|| vec![AuthorKind::Human]);
        let path = resolve_session(
            subscription.session.as_deref(),
            self.forced_project.as_deref(),
        )
        .map_err(|e| ErrorData::invalid_params(format!("{e:#}"), None))?;
        let session = id_from_path(&path)
            .map_err(|e| ErrorData::internal_error(e.to_string(), None))?
            .to_string();
        let records =
            read_records(&path).map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
        let now = OffsetDateTime::now_utc();
        let (mut position, truncated) = start_position(
            &records,
            &session,
            params.cursor.as_deref(),
            params.max_age_ms,
            now,
        );
        let stream = Stream {
            ctx,
            session,
            project: self.project.clone(),
        };
        stream
            .send(
                "notifications/events/active",
                json!({
                    "cursor": cursor(&stream.session, position),
                    "truncated": truncated,
                    "heartbeatMs": HEARTBEAT.as_millis(),
                }),
            )
            .await?;

        let mut watcher = SessionWatcher::new(&path);
        // Replayed records are reported as soon as the stream opens.
        let mut dirty_since = (position < records.len() as u64).then(|| Instant::now() - QUIET);
        let mut last_sent = Instant::now();
        let mut tick = tokio::time::interval(POLL);
        loop {
            tokio::select! {
                _ = stream.ctx.ct.cancelled() => return Ok(stream.final_result()),
                _ = tick.tick() => {}
            }
            if let Some(fingerprint) = watcher.changed() {
                watcher.acknowledge(fingerprint);
                dirty_since = Some(Instant::now());
            }
            if let Some(since) = dirty_since
                && since.elapsed() >= QUIET
            {
                // A read can catch a line still being written; leave the change
                // pending and try again on the next tick.
                if let Ok(records) = read_records(&path) {
                    dirty_since = None;
                    if let Some(data) = stream.occurrence_data(&records, position, &authors) {
                        let to = records.len() as u64;
                        stream.send_event(position, to, data).await?;
                        last_sent = Instant::now();
                    }
                    position = records.len() as u64;
                }
            }
            if last_sent.elapsed() >= HEARTBEAT {
                stream
                    .send(
                        "notifications/events/heartbeat",
                        json!({ "cursor": cursor(&stream.session, position) }),
                    )
                    .await?;
                last_sent = Instant::now();
            }
        }
    }
}

/// One open push subscription: its request context, for the subscription id
/// and the client to write to, and the session it watches.
struct Stream {
    ctx: RequestContext<RoleServer>,
    session: String,
    project: String,
}

impl Stream {
    /// Write the `notifications/events/*` message `method` with `params`,
    /// tagged with this stream's subscription id. Fails once the client is
    /// gone, which ends the stream.
    async fn send(&self, method: &str, mut params: Value) -> Result<(), ErrorData> {
        params["_meta"] = json!({ "io.modelcontextprotocol/subscriptionId": self.id() });
        let notification = CustomNotification::new(method, Some(params));
        self.ctx
            .peer
            .send_notification(ServerNotification::CustomNotification(notification))
            .await
            .map_err(|e| ErrorData::internal_error(e.to_string(), None))
    }

    /// Report the records from `from` up to `to` as one occurrence.
    async fn send_event(&self, from: u64, to: u64, data: Value) -> Result<(), ErrorData> {
        let timestamp = OffsetDateTime::now_utc()
            .format(&Rfc3339)
            .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
        self.send(
            "notifications/events/event",
            json!({
                "eventId": format!("{}:{from}-{to}", self.session),
                "name": COMMENTS_CHANGED,
                "timestamp": timestamp,
                "data": data,
                "cursor": cursor(&self.session, to),
            }),
        )
        .await
    }

    /// The payload reporting the comment changes in `records` from `from` by
    /// the `authors` kinds, or `None` when there are none to report.
    fn occurrence_data(
        &self,
        records: &[Record],
        from: u64,
        authors: &[AuthorKind],
    ) -> Option<Value> {
        let changes = comment_changes(records, from, authors);
        if changes.is_empty() {
            return None;
        }
        // Numbers and the open count come from the folded state; a log that
        // fails to fold still reports its changes, without them.
        let state = fold(records).ok();
        let number = |id: ulid::Ulid| {
            state
                .as_ref()
                .and_then(|state| state.comments.iter().find(|c| c.id == id))
                .and_then(|comment| comment.number)
                .map(|number| number.0)
        };
        let open = state.as_ref().map(|state| open_threads(&state.comments));
        let changes: Vec<Value> = changes
            .iter()
            .map(|change| {
                json!({
                    "number": number(change.id),
                    "id": change.id.to_string(),
                    "change": change.change,
                    "author": change.author.name,
                    "authorKind": change.author.kind,
                })
            })
            .collect();
        Some(json!({
            "session": self.session,
            "project": self.project,
            "fromSeq": from,
            "toSeq": records.len(),
            "changes": changes,
            "openComments": open,
        }))
    }

    /// The JSON-RPC id of this stream's `events/stream` request, the
    /// subscription id every message carries.
    fn id(&self) -> Value {
        match &self.ctx.id {
            RequestId::Number(n) => json!(n),
            RequestId::String(s) => json!(s.as_ref()),
        }
    }

    /// The empty final frame of the stream. Clients must not depend on it.
    fn final_result(&self) -> CustomResult {
        CustomResult::new(final_frame(self.id()))
    }
}

/// How many threads still need attention: root comments neither resolved nor
/// withdrawn. A reply has its own resolved state, but answering a thread does
/// not leave new work behind, so replies are not counted.
fn open_threads(comments: &[CommentState]) -> usize {
    comments
        .iter()
        .filter(|comment| comment.reply_to().is_none() && !comment.deleted && !comment.resolved)
        .count()
}

/// The cursor naming `position`, the next `seq` to read in `session`.
fn cursor(session: &str, position: u64) -> String {
    format!("{session}:{position}")
}

/// Where a stream over `session`'s `records` starts, and whether that skips
/// events the client asked for. No cursor starts from now. A cursor for this
/// session resumes from its position; one that is malformed, names another
/// session, or points past the end restarts from now and reports the gap.
/// `max_age_ms` moves a replay forward past records older than that, also
/// reported as a gap.
fn start_position(
    records: &[Record],
    session: &str,
    supplied: Option<&str>,
    max_age_ms: Option<u64>,
    now: OffsetDateTime,
) -> (u64, bool) {
    let end = records.len() as u64;
    let Some(supplied) = supplied else {
        return (end, false);
    };
    let resumed = supplied
        .rsplit_once(':')
        .filter(|(id, _)| *id == session)
        .and_then(|(_, position)| position.parse::<u64>().ok())
        .filter(|position| *position <= end);
    let Some(position) = resumed else {
        return (end, true);
    };
    let Some(max_age) = max_age_ms else {
        return (position, false);
    };
    let floor = now - Duration::from_millis(max_age);
    let fresh = records
        .iter()
        .skip(usize::try_from(position).unwrap_or(usize::MAX))
        .find(|record| record.at >= floor)
        .map_or(end, |record| record.seq.get());
    (fresh, fresh > position)
}

/// One comment change worth reporting.
#[derive(Debug, Clone, PartialEq)]
struct CommentChange {
    id: ulid::Ulid,
    change: &'static str,
    author: Author,
}

/// The comment changes in `records` from `seq` `from` on, made locally by an
/// author of one of the `authors` kinds, one per comment and kind of change in
/// log order. Forge imports, sync bookkeeping, and automatic re-anchors are
/// not changes a reviewer made, so they are left out.
fn comment_changes(records: &[Record], from: u64, authors: &[AuthorKind]) -> Vec<CommentChange> {
    let mut changes: Vec<CommentChange> = Vec::new();
    for record in records.iter().filter(|record| record.seq.get() >= from) {
        let RecordBody::CommentEvent(event) = &record.body else {
            continue;
        };
        if event.origin.is_some() || !authors.contains(&event.author.kind) {
            continue;
        }
        let change = match &event.kind {
            CommentEventKind::Create(_) => "created",
            CommentEventKind::Edit { .. } => "edited",
            CommentEventKind::Resolve { resolved: true } => "resolved",
            CommentEventKind::Resolve { resolved: false } => "reopened",
            CommentEventKind::Delete => "deleted",
            CommentEventKind::SetDisposition { .. } => "verdict",
            CommentEventKind::Link { .. }
            | CommentEventKind::Synced { .. }
            | CommentEventKind::Reanchor(_) => continue,
        };
        let change = CommentChange {
            id: event.id,
            change,
            author: event.author.clone(),
        };
        if !changes.contains(&change) {
            changes.push(change);
        }
    }
    changes
}

#[cfg(test)]
mod tests {
    use time::OffsetDateTime;
    use time::macros::datetime;
    use ulid::Ulid;
    use wiff_core::comment::{edit_event, resolve_event};
    use wiff_core::record::{
        Author, AuthorKind, CommentCreate, CommentEvent, CommentEventKind, CommentTarget,
        ExternalKind, ExternalRef, ForgeId, Record, RecordBody, Seq, VersionNumber,
    };

    use serde_json::json;
    use wiff_core::review::CommentState;

    use super::{
        CommentChange, comment_changes, final_frame, list_result, open_threads, start_position,
    };

    fn author(name: &str, kind: AuthorKind) -> Author {
        Author {
            name: name.to_string(),
            kind,
        }
    }

    fn create(id: Ulid, by: Author) -> RecordBody {
        RecordBody::CommentEvent(CommentEvent {
            id,
            author: by,
            authored_at: None,
            origin: None,
            kind: CommentEventKind::Create(CommentCreate {
                target: CommentTarget::File {
                    file: "src/lib.rs".to_string(),
                },
                version: VersionNumber(0),
                anchor: None,
                body: "why?".to_string(),
                disposition: None,
            }),
        })
    }

    /// Number `bodies` as consecutive records from seq 0, a minute apart from
    /// 12:00.
    fn log(bodies: Vec<RecordBody>) -> Vec<Record> {
        bodies
            .into_iter()
            .enumerate()
            .map(|(seq, body)| Record {
                seq: Seq(seq as u64),
                at: datetime!(2026-12-14 12:00 UTC) + time::Duration::minutes(seq as i64),
                body,
            })
            .collect()
    }

    #[test]
    fn only_the_subscribed_authors_local_changes_are_reported() {
        // The human creates and edits #1; the agent replies with #2 and
        // resolves #1; a forge import edits #1 again. Subscribed to humans,
        // only the human's two changes count, so the agent's answer does not
        // wake it again. Repeating the same change on a comment reports it once.
        let human = author("nicolas", AuthorKind::Human);
        let agent = author("assistant", AuthorKind::Agent);
        let (first, reply) = (Ulid::from_parts(1, 1), Ulid::from_parts(2, 2));
        let mut imported = edit_event(first, human.clone(), "from the forge".to_string());
        if let RecordBody::CommentEvent(event) = &mut imported {
            event.origin = Some(ExternalRef {
                forge: ForgeId {
                    provider: "github".to_string(),
                    host: "github.com".to_string(),
                },
                kind: ExternalKind::ReviewComment,
                id: "1".to_string(),
                url: None,
            });
        }
        let records = log(vec![
            create(first, human.clone()),
            edit_event(first, human.clone(), "why not?".to_string()),
            edit_event(first, human.clone(), "why not, really?".to_string()),
            create(reply, agent.clone()),
            resolve_event(first, agent.clone(), true),
            imported,
        ]);
        wince::assert_eq!(
            comment_changes(&records, 0, &[AuthorKind::Human]),
            vec![
                CommentChange {
                    id: first,
                    change: "created",
                    author: human.clone(),
                },
                CommentChange {
                    id: first,
                    change: "edited",
                    author: human,
                },
            ]
        );
        // From seq 3 on only the agent wrote, so a human subscription is quiet
        // while an agent one sees the reply and the resolve.
        wince::assert_eq!(comment_changes(&records, 3, &[AuthorKind::Human]), vec![]);
        wince::assert_eq!(
            comment_changes(&records, 3, &[AuthorKind::Agent]),
            vec![
                CommentChange {
                    id: reply,
                    change: "created",
                    author: agent.clone(),
                },
                CommentChange {
                    id: first,
                    change: "resolved",
                    author: agent,
                },
            ]
        );
    }

    #[test]
    fn a_stream_starts_from_now_or_resumes_from_its_cursor() {
        let human = author("nicolas", AuthorKind::Human);
        let records = log(vec![
            create(Ulid::from_parts(1, 1), human.clone()),
            create(Ulid::from_parts(2, 2), human.clone()),
            create(Ulid::from_parts(3, 3), human),
        ]);
        let now: OffsetDateTime = datetime!(2026-12-14 12:10 UTC);
        let start = |cursor: Option<&str>, max_age_ms: Option<u64>| {
            start_position(&records, "SES", cursor, max_age_ms, now)
        };
        wince::assert_eq!(
            [
                // No cursor starts from now, at the end of the log.
                start(None, None),
                // A cursor for this session resumes where it left off.
                start(Some("SES:1"), None),
                // Another session's cursor, a malformed one, or one past the
                // end restarts from now and reports the gap.
                start(Some("OTHER:1"), None),
                start(Some("garbage"), None),
                start(Some("SES:9"), None),
                // Records are 12:00, 12:01, 12:02; at 12:10 an eight-minute
                // floor (12:02) skips seq 1 and replays from seq 2, reporting
                // the gap, while a twelve-minute floor skips nothing.
                start(Some("SES:1"), Some(8 * 60 * 1000)),
                start(Some("SES:1"), Some(12 * 60 * 1000)),
            ],
            [
                (3, false),
                (1, false),
                (3, true),
                (3, true),
                (3, true),
                (2, true),
                (1, false),
            ]
        );
    }

    /// A comment as the fold would leave it, on a whole file or as a reply to
    /// `reply_to`, with the given resolved and withdrawn state.
    fn state(id: u128, reply_to: Option<u128>, resolved: bool, deleted: bool) -> CommentState {
        let by = author("nicolas", AuthorKind::Human);
        CommentState {
            id: Ulid(id),
            author: by.clone(),
            target: match reply_to {
                Some(parent) => CommentTarget::Comment { id: Ulid(parent) },
                None => CommentTarget::File {
                    file: "src/lib.rs".to_string(),
                },
            },
            version: VersionNumber(0),
            anchor: None,
            body: "why?".to_string(),
            created_at: OffsetDateTime::UNIX_EPOCH,
            updated_at: OffsetDateTime::UNIX_EPOCH,
            updated_by: by,
            resolved,
            resolved_by: None,
            resolved_at: None,
            deleted,
            deleted_by: None,
            deleted_at: None,
            disposition: None,
            confidence: None,
            origin: None,
            synced: None,
            number: None,
            created_seq: Seq(0),
            updated_seq: Seq(0),
        }
    }

    #[test]
    fn open_threads_count_unresolved_roots_but_not_replies() {
        // #1 is resolved but its reply #2 is still open, the state an agent
        // leaves after answering; #3 is open; #4 was withdrawn. Only #3 needs
        // attention, so the open reply does not inflate the count.
        let comments = vec![
            state(1, None, true, false),
            state(2, Some(1), false, false),
            state(3, None, false, false),
            state(4, None, false, true),
        ];
        wince::assert_eq!(open_threads(&comments), 1);
    }

    #[test]
    fn hand_built_results_carry_the_result_type() {
        // Protocol revision 2026-07-28 rejects a result without `resultType`,
        // which rmcp adds only to the results it builds itself, so both results
        // built here must carry it. The event list is the client's contract for
        // subscribing, so it is pinned whole.
        wince::assert_eq!(
            final_frame(json!(7)),
            json!({
                "resultType": "complete",
                "_meta": { "io.modelcontextprotocol/subscriptionId": 7 }
            })
        );
        #[rustfmt::skip]
        wince::snapshot_str!(
            serde_json::to_string_pretty(&list_result()).expect("serializes"),
            r#"{
  "events": [
    {
      "delivery": [
        "push"
      ],
      "description": "Fires when comments in a wiff review session are created, edited, resolved, reopened, deleted, or given a verdict by the subscribed author kinds (humans by default). Saves in quick succession are combined into one event. The payload names the comments but not their text; read them with `wiff render`.",
      "inputSchema": {
        "additionalProperties": false,
        "properties": {
          "authors": {
            "description": "Author kinds whose changes fire the event. Defaults to [\"human\"].",
            "items": {
              "enum": [
                "human",
                "agent"
              ],
              "type": "string"
            },
            "type": "array"
          },
          "session": {
            "description": "Session id or unique prefix. Defaults to the project's active session.",
            "type": "string"
          }
        },
        "type": "object"
      },
      "name": "comments_changed",
      "payloadSchema": {
        "properties": {
          "changes": {
            "items": {
              "properties": {
                "author": {
                  "type": "string"
                },
                "authorKind": {
                  "enum": [
                    "human",
                    "agent"
                  ],
                  "type": "string"
                },
                "change": {
                  "enum": [
                    "created",
                    "edited",
                    "resolved",
                    "reopened",
                    "deleted",
                    "verdict"
                  ],
                  "type": "string"
                },
                "id": {
                  "type": "string"
                },
                "number": {
                  "type": [
                    "integer",
                    "null"
                  ]
                }
              },
              "type": "object"
            },
            "type": "array"
          },
          "fromSeq": {
            "type": "integer"
          },
          "openComments": {
            "description": "Threads still open: root comments neither resolved nor withdrawn.",
            "type": "integer"
          },
          "project": {
            "type": "string"
          },
          "session": {
            "type": "string"
          },
          "toSeq": {
            "type": "integer"
          }
        },
        "type": "object"
      },
      "title": "Review comments changed"
    }
  ],
  "resultType": "complete"
}"#,
        );
    }
}
