use acp_thread::{
    CREATE_THREAD, CREATE_WORKTREE, CreateZedThread, CreateZedWorktree, DELETE_WORKTREE,
    DeleteZedWorktree, GET_THREAD_STATUS, GetZedThreadStatus, LIST_AGENTS_AND_MODELS,
    LIST_AGENTS_AND_MODELS_DESCRIPTION, LIST_PROJECTS, LIST_THREADS, LIST_WORKTREES, ListZedAgents,
    ListZedProjects, ListZedThreads, ListZedWorktrees, READ_THREAD, ReadZedThread, SEARCH_THREADS,
    SEND_THREAD_MESSAGE, STOP_THREAD, SearchZedThreads, SendZedThreadMessage, StopZedThread,
    ThreadTitleSetter, ZedWorkspaceToolCall,
};
use agent_client_protocol::{
    Agent, ConnectionTo, Dispatch, DynamicHandlerGuard, HandleDispatchFrom, Handled,
    v1::schema as v1, v2::schema as v2,
};
use anyhow::{Context as _, Result};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use gpui::{App, Entity, Task};
use language_model::tool_schema::root_schema_for;
use project::Project;
use serde_json::{Value, json};
use std::{
    net::{Ipv4Addr, TcpListener},
    sync::{Arc, Weak},
};
use util::ResultExt as _;
use uuid::Uuid;

const SERVER_NAME: &str = "zed_thread";
const MCP_VERSION: &str = "2026-07-28";

async fn mcp_result(
    tool: &ThreadTitleSetter,
    method: &str,
    params: &Value,
) -> Result<Value, Value> {
    let info = json!({"name": SERVER_NAME, "version": "1"});
    let capabilities = json!({"tools": {}});
    match method {
        "initialize" => {
            let version = params["protocolVersion"]
                .as_str()
                .filter(|version| {
                    ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"].contains(version)
                })
                .unwrap_or("2025-11-25");
            Ok(
                json!({"serverInfo": info, "capabilities": capabilities, "protocolVersion": version}),
            )
        }
        "server/discover" => Ok(json!({
            "resultType": "complete", "supportedVersions": [MCP_VERSION],
            "capabilities": capabilities, "ttlMs": 0, "cacheScope": "private",
            "_meta": {"io.modelcontextprotocol/serverInfo": info}
        })),
        "ping" => Ok(json!({"resultType": "complete"})),
        "tools/list" => {
            let mut tools = vec![json!({
                "name": ThreadTitleSetter::TOOL_NAME, "description": ThreadTitleSetter::DESCRIPTION,
                "inputSchema": {"type":"object","properties":{"title":{"type":"string"}},"required":["title"],"additionalProperties":false}
            })];
            if tool.workspace_tools.is_some() {
                tools.push(json!({
                    "name": LIST_AGENTS_AND_MODELS, "description": LIST_AGENTS_AND_MODELS_DESCRIPTION,
                    "inputSchema": root_schema_for::<ListZedAgents>(),
                }));
                for (name, schema) in [
                    (LIST_PROJECTS, root_schema_for::<ListZedProjects>()),
                    (CREATE_WORKTREE, root_schema_for::<CreateZedWorktree>()),
                    (CREATE_THREAD, root_schema_for::<CreateZedThread>()),
                    (LIST_THREADS, root_schema_for::<ListZedThreads>()),
                    (LIST_WORKTREES, root_schema_for::<ListZedWorktrees>()),
                    (
                        SEND_THREAD_MESSAGE,
                        root_schema_for::<SendZedThreadMessage>(),
                    ),
                    (READ_THREAD, root_schema_for::<ReadZedThread>()),
                    (SEARCH_THREADS, root_schema_for::<SearchZedThreads>()),
                    (STOP_THREAD, root_schema_for::<StopZedThread>()),
                    (DELETE_WORKTREE, root_schema_for::<DeleteZedWorktree>()),
                    (GET_THREAD_STATUS, root_schema_for::<GetZedThreadStatus>()),
                ] {
                    tools.push(json!({"name": name, "description": schema.get("description"), "inputSchema": schema}));
                }
            }
            Ok(json!({"resultType":"complete", "ttlMs":0, "cacheScope":"private", "tools": tools}))
        }
        "tools/call" => {
            let result = if params["name"] == ThreadTitleSetter::TOOL_NAME {
                let Some(title) = params["arguments"]
                    .as_object()
                    .filter(|arguments| arguments.len() == 1)
                    .and_then(|arguments| arguments.get("title"))
                    .and_then(Value::as_str)
                else {
                    return Err(
                        json!({"code":-32602,"message":"Expected set_zed_thread_title with a single title string"}),
                    );
                };
                tool.rename(title.to_owned())
                    .await
                    .map(|title| (title, false))
            } else if let Some(workspace_tools) = &tool.workspace_tools {
                let call = serde_json::from_value::<ZedWorkspaceToolCall>(json!({
                    "name": params["name"],
                    "arguments": params.get("arguments").cloned().unwrap_or_else(|| json!({})),
                }))
                .map_err(|error| json!({"code":-32602,"message":error.to_string()}))?;
                workspace_tools
                    .call(call)
                    .await
                    .map(|value| (value.to_string(), value.get("error").is_some()))
                    .or_else(|error| Ok((json!({"error": format!("{error:#}")}).to_string(), true)))
            } else {
                return Err(json!({"code":-32602,"message":"Unknown Zed thread tool"}));
            };
            let (text, failed) = match result {
                Ok(result) => result,
                Err(error) => (error.to_string(), true),
            };
            Ok(
                json!({"resultType":"complete","content":[{"type":"text","text":text}],"isError":failed}),
            )
        }
        _ => Err(json!({"code":-32601,"message":"Unknown MCP method"})),
    }
}

struct TitleHandler {
    id: String,
    tool: ThreadTitleSetter,
}

impl HandleDispatchFrom<Agent> for TitleHandler {
    async fn handle_dispatch_from(
        &mut self,
        message: Dispatch,
        connection: ConnectionTo<Agent>,
    ) -> Result<Handled<Dispatch>, agent_client_protocol::Error> {
        let Dispatch::Request(request, responder) = message else {
            return Ok(Handled::No {
                message,
                retry: false,
            });
        };
        if request.method() != "mcp/message"
            || request.params()["serverId"].as_str() != Some(&self.id)
        {
            return Ok(Handled::No {
                message: Dispatch::Request(request, responder),
                retry: false,
            });
        }
        let Ok(request) = serde_json::from_value::<v2::MessageMcpRequest>(request.into_parts().1)
        else {
            responder.respond_with_error(agent_client_protocol::Error::invalid_params())?;
            return Ok(Handled::Yes);
        };
        let tool = self.tool.clone();
        connection.spawn(async move {
            let response = responder
                .cancellation()
                .run_until_cancelled(async {
                    Ok(
                        match mcp_result(&tool, &request.method, &Value::from(request.params)).await
                        {
                            Ok(result) => json!({"result":result}),
                            Err(error) => json!({"error":error}),
                        },
                    )
                })
                .await;
            responder.respond_with_result(response)
        })?;
        Ok(Handled::Yes)
    }

    fn describe_chain(&self) -> impl std::fmt::Debug {
        SERVER_NAME
    }
}

struct Bridge {
    // An accepted HTTP connection can outlive the session that owned the listener.
    session: Weak<()>,
    authorization: String,
    tool: ThreadTitleSetter,
}

async fn http_message(
    State(bridge): State<Arc<Bridge>>,
    headers: HeaderMap,
    Json(message): Json<Value>,
) -> Response {
    if bridge.session.strong_count() == 0 {
        return StatusCode::GONE.into_response();
    }
    if headers.contains_key("origin")
        || headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            != Some(&bridge.authorization)
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(method) = message["method"]
        .as_str()
        .filter(|_| message["jsonrpc"] == "2.0")
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Some(id) = message.get("id") else {
        return StatusCode::ACCEPTED.into_response();
    };
    if !(id.is_string() || id.is_i64() || id.is_u64()) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let response = match mcp_result(&bridge.tool, method, &message["params"]).await {
        Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
        Err(error) => json!({"jsonrpc":"2.0","id":id,"error":error}),
    };
    Json(response).into_response()
}

// Keep the registration alive only while its session is owned by Zed.
pub(super) enum Registration {
    Acp {
        _guard: DynamicHandlerGuard<Agent>,
    },
    Bridge {
        _server: Task<()>,
        _session: Arc<()>,
    },
}

pub(super) fn register(
    tool: Option<ThreadTitleSetter>,
    connection: ConnectionTo<Agent>,
    supports_acp: bool,
    supports_http: bool,
    supports_stdio: bool,
    project: &Entity<Project>,
    cx: &App,
) -> Result<Option<(Registration, v2::McpServer)>> {
    let Some(tool) = tool else { return Ok(None) };
    let project = project.read(cx);
    let ids = project
        .context_server_store()
        .read(cx)
        .configured_server_ids();
    let mut name = SERVER_NAME.to_owned();
    for suffix in 2.. {
        if !ids.iter().any(|id| id.0.as_ref() == name.as_str()) {
            break;
        }
        name = format!("{SERVER_NAME}_{suffix}");
    }
    if supports_acp {
        let id = Uuid::new_v4().to_string();
        let server = v2::McpServer::Acp(v2::McpServerAcp::new(name, id.clone()));
        let guard = connection.add_dynamic_handler(TitleHandler { id, tool })?;
        return Ok(Some((Registration::Acp { _guard: guard }, server)));
    }
    if !project.is_local() || !(supports_http || supports_stdio) {
        return Ok(None);
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let token = format!("zed-thread-{}", Uuid::new_v4());
    let authorization = format!("Bearer {token}");
    let server = if supports_http {
        v2::McpServer::Http(
            v2::McpServerHttp::new(name, format!("http://127.0.0.1:{port}/mcp"))
                .headers(vec![v2::HttpHeader::new("Authorization", &authorization)]),
        )
    } else {
        v2::McpServer::Stdio(
            v2::McpServerStdio::new(name, std::env::current_exe()?)
                .args(vec!["--thread-title-mcp".to_owned(), port.to_string()])
                .env(vec![v2::EnvVariable::new(
                    ThreadTitleSetter::TOKEN_ENV,
                    token,
                )]),
        )
    };
    let session = Arc::new(());
    let bridge = Arc::new(Bridge {
        session: Arc::downgrade(&session),
        authorization,
        tool,
    });
    let app = Router::new()
        .route("/mcp", post(http_message))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .with_state(bridge);
    let task = gpui_tokio::Tokio::spawn_result(cx, async move {
        axum::Server::from_tcp(listener)?
            .serve(app.into_make_service())
            .await?;
        Ok(())
    });
    let server_task = cx.background_executor().spawn(async move {
        task.await.log_err();
    });
    Ok(Some((
        Registration::Bridge {
            _server: server_task,
            _session: session,
        },
        server,
    )))
}

pub(super) fn attach_v1(
    servers: &mut Vec<v1::McpServer>,
    registration: Option<(Registration, v2::McpServer)>,
) -> Result<Option<Registration>> {
    let Some((guard, server)) = registration else {
        return Ok(None);
    };
    servers.push(
        serde_json::from_value(serde_json::to_value(server)?)
            .context("Invalid thread MCP server")?,
    );
    Ok(Some(guard))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    async fn zed_thread_mcp_discovers_workspace_tools(cx: &mut gpui::TestAppContext) {
        let tool = cx.update(|cx| {
            let mut tool = ThreadTitleSetter::new(|title, _| Task::ready(Ok(title.into())), cx);
            tool.workspace_tools = Some(acp_thread::ZedWorkspaceTools::new(
                |request, _| {
                    let result = match request {
                        ZedWorkspaceToolCall::ListAgentsAndModels(_) => json!({"agents": []}),
                        ZedWorkspaceToolCall::ListProjects(_) => json!({"projects": []}),
                        ZedWorkspaceToolCall::ListThreads(_) => json!({"threads": []}),
                        ZedWorkspaceToolCall::ListWorktrees(_) => json!({"worktrees": []}),
                        ZedWorkspaceToolCall::SendThreadMessage(request) => {
                            json!({"thread_id": request.thread_id, "message": request.message, "turn_id": "turn"})
                        }
                        ZedWorkspaceToolCall::ReadThread(request) => json!(request),
                        ZedWorkspaceToolCall::SearchThreads(request) => json!(request),
                        ZedWorkspaceToolCall::StopThread(request) => json!(request),
                        ZedWorkspaceToolCall::DeleteWorktree(request) => json!(request),
                        ZedWorkspaceToolCall::GetThreadStatus(request) => {
                            json!({"thread_id": request.thread_id, "turn_id": request.turn_id, "wait_ms": request.wait_ms})
                        }
                        ZedWorkspaceToolCall::CreateWorktree(request) => {
                            json!({"worktree": request.worktree_name, "project_id": request.project_id})
                        }
                        ZedWorkspaceToolCall::CreateThread(request) => {
                            json!({
                                "error": "Agent failed to start",
                                "worktree": request.worktree,
                                "model": request.model,
                                "reasoning_effort": request.reasoning_effort,
                            })
                        }
                    };
                    Task::ready(Ok(result))
                },
                cx,
            ));
            tool
        });
        let list = mcp_result(&tool, "tools/list", &Value::Null).await.unwrap();
        let tools = list["tools"].as_array().unwrap();
        assert_eq!(
            tools
                .iter()
                .map(|tool| tool["name"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                ThreadTitleSetter::TOOL_NAME,
                LIST_AGENTS_AND_MODELS,
                LIST_PROJECTS,
                CREATE_WORKTREE,
                CREATE_THREAD,
                LIST_THREADS,
                LIST_WORKTREES,
                SEND_THREAD_MESSAGE,
                READ_THREAD,
                SEARCH_THREADS,
                STOP_THREAD,
                DELETE_WORKTREE,
                GET_THREAD_STATUS,
            ]
        );
        assert_eq!(
            tools[4]["inputSchema"]["required"],
            json!(["title", "prompt"])
        );

        let result = mcp_result(
            &tool,
            "tools/call",
            &json!({"name": LIST_AGENTS_AND_MODELS}),
        )
        .await
        .unwrap();
        assert_eq!(result["content"][0]["text"], r#"{"agents":[]}"#);
        let result = mcp_result(&tool, "tools/call", &json!({"name": LIST_PROJECTS}))
            .await
            .unwrap();
        assert_eq!(result["content"][0]["text"], r#"{"projects":[]}"#);
        let result = mcp_result(
            &tool,
            "tools/call",
            &json!({"name": CREATE_WORKTREE, "arguments": {"worktree_name": "review", "project_id": "another-project"}}),
        )
        .await
        .unwrap();
        let checkout: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(
            checkout,
            json!({"worktree": "review", "project_id": "another-project"})
        );
        let result = mcp_result(
            &tool,
            "tools/call",
            &json!({"name": CREATE_THREAD, "arguments": {"title": "Review", "prompt": "Review", "worktree": "review", "model": "review-model", "reasoning_effort": "high"}}),
        )
        .await
        .unwrap();
        assert_eq!(result["isError"], true);
        let failure: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(failure["worktree"], "review");
        assert_eq!(failure["model"], "review-model");
        assert_eq!(failure["reasoning_effort"], "high");

        for (name, arguments, expected) in [
            (
                READ_THREAD,
                json!({"thread_id": "t", "include_tool_calls":true}),
                json!({"thread_id":"t", "include_tool_calls":true, "limit":null, "cursor":null}),
            ),
            (
                SEARCH_THREADS,
                json!({"query":"review"}),
                json!({"query":"review", "project_id":null, "since":null, "before":null, "cursor":null}),
            ),
            (
                STOP_THREAD,
                json!({"thread_id":"t"}),
                json!({"thread_id":"t"}),
            ),
            (
                DELETE_WORKTREE,
                json!({"worktree":"w"}),
                json!({"worktree":"w"}),
            ),
            (LIST_THREADS, json!({}), json!({"threads": []})),
            (LIST_WORKTREES, json!({}), json!({"worktrees": []})),
            (
                SEND_THREAD_MESSAGE,
                json!({"thread_id": "thread", "message": "Follow up"}),
                json!({"thread_id": "thread", "message": "Follow up", "turn_id": "turn"}),
            ),
            (
                GET_THREAD_STATUS,
                json!({"thread_id": "thread", "turn_id": "turn", "wait_ms": 50}),
                json!({"thread_id": "thread", "turn_id": "turn", "wait_ms": 50}),
            ),
        ] {
            let response = mcp_result(
                &tool,
                "tools/call",
                &json!({"name": name, "arguments": arguments}),
            )
            .await
            .unwrap();
            assert_eq!(response["isError"], false);
            let result: Value =
                serde_json::from_str(response["content"][0]["text"].as_str().unwrap()).unwrap();
            assert_eq!(result, expected);
        }
    }

    #[gpui::test]
    async fn released_registration_invalidates_retained_handler(cx: &mut gpui::TestAppContext) {
        let session = Arc::new(());
        let bridge = Arc::new(Bridge {
            authorization: "test".into(),
            session: Arc::downgrade(&session),
            tool: cx
                .update(|cx| ThreadTitleSetter::new(|title, _| Task::ready(Ok(title.into())), cx)),
        });
        let registration = Registration::Bridge {
            _server: Task::ready(()),
            _session: session,
        };
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "test".parse().unwrap());
        let request = Json(json!({"jsonrpc": "2.0", "method":"tools/list", "id":1}));
        assert_eq!(
            http_message(State(bridge.clone()), headers.clone(), request.clone())
                .await
                .status(),
            StatusCode::OK
        );
        drop(registration);
        assert_eq!(
            http_message(State(bridge), headers, request).await.status(),
            StatusCode::GONE
        );
    }
}
