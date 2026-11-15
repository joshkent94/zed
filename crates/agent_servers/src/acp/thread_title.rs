use acp_thread::ThreadTitleSetter;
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
        "tools/list" => Ok(
            json!({"resultType":"complete", "ttlMs":0, "cacheScope":"private", "tools": [{
                "name": ThreadTitleSetter::TOOL_NAME, "description": ThreadTitleSetter::DESCRIPTION,
                "inputSchema": {"type":"object","properties":{"title":{"type":"string"}},"required":["title"],"additionalProperties":false}
            }]}),
        ),
        "tools/call" => {
            let arguments = params["arguments"].as_object();
            let Some(title) = arguments
                .filter(|arguments| arguments.len() == 1)
                .and_then(|arguments| arguments.get("title"))
                .and_then(Value::as_str)
                .filter(|_| params["name"] == ThreadTitleSetter::TOOL_NAME)
            else {
                return Err(
                    json!({"code":-32602,"message":"Expected set_zed_thread_title with a single title string"}),
                );
            };
            let (text, failed) = match tool.rename(title.to_owned()).await {
                Ok(title) => (title, false),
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
