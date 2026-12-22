//! MCP front end that exposes the command registry as tools, over stdio or the app's socket.

#[cfg(unix)]
pub mod socket;

use std::sync::{Arc, Mutex, PoisonError};

use commands::{Command, Session};
use engine::Origin;
use rmcp::{
    ErrorData, RoleServer, ServerHandler, ServiceExt,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
        ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
        ToolAnnotations,
    },
    service::RequestContext,
};
use serde_json::Value;

struct Server {
    commands: Vec<Command>,
    session: Arc<Mutex<Session>>,
    instructions: &'static str,
    /// Called after every command that may have changed something.
    on_change: Arc<dyn Fn() + Send + Sync>,
}

impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                "docs-binder",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(self.instructions)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let tools = self.commands.iter().map(|c| {
            let schema = c.schema.as_object().cloned().unwrap_or_default();
            Tool::new(c.name, c.description, schema).with_annotations(
                ToolAnnotations::new()
                    .read_only(c.read_only)
                    .destructive(false),
            )
        });
        Ok(ListToolsResult::with_all_items(tools.collect()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let command = self
            .commands
            .iter()
            .find(|c| c.name == request.name)
            .ok_or_else(|| {
                ErrorData::invalid_params(format!("unknown tool {}", request.name), None)
            })?;
        let client = context
            .peer
            .peer_info()
            .map_or_else(String::new, |i| i.client_info.name.clone());
        let args = Value::Object(request.arguments.unwrap_or_default());
        // Snapshots are swapped whole, so a panic cannot leave a half-edited document behind.
        let mut session = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        session.origin = Origin::Mcp { client };
        let result = (command.run)(&mut session, args);
        drop(session);
        if !command.read_only {
            (self.on_change)();
        }
        Ok(match result {
            Ok(value) => CallToolResult::structured(value),
            Err(e) => CallToolResult::error(vec![ContentBlock::text(e.to_string())]),
        }
        .into())
    }
}

/// Serves until the client closes stdin: through the running app, or alone when there is none.
pub fn serve_stdio() -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(async {
        // shortcut: Windows always works without the app, add a named pipe when the app is built there
        #[cfg(unix)]
        if let Ok(stream) = tokio::net::UnixStream::connect(socket::path()?).await {
            return Ok(socket::relay(stream).await?);
        }
        let server = Server {
            commands: commands::commands(false),
            session: Arc::new(Mutex::new(Session::new(
                Origin::Mcp {
                    client: String::new(),
                },
                false,
            ))),
            instructions: "Open a document, read the paragraphs you need, edit them, then save. Edits are saved to a new file; the original is never changed.",
            on_change: Arc::new(|| {}),
        };
        server
            .serve(rmcp::transport::stdio())
            .await?
            .waiting()
            .await?;
        Ok(())
    });
    // A pending read on stdin would block a normal shutdown.
    runtime.shutdown_background();
    result
}
