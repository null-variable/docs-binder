//! Local socket through which `docs-binder mcp` reaches the running app.

use std::{
    fs, io,
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use commands::Session;
use rmcp::ServiceExt;
use tokio::io::AsyncWriteExt;

use crate::Server;

pub fn path() -> io::Result<PathBuf> {
    dirs::data_local_dir()
        .map(|dir| dir.join("docs-binder/run/mcp.sock"))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no user data directory"))
}

/// Binds the socket for the current user only. Fails with `AddrInUse` when an app already serves it.
pub fn bind(path: &Path) -> io::Result<UnixListener> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
        // Closed before the socket exists, so there is no moment when others can connect.
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    if UnixStream::connect(path).is_ok() {
        return Err(io::ErrorKind::AddrInUse.into());
    }
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// Serves clients on the app's session. Blocks, so give it its own thread.
pub fn serve(
    listener: UnixListener,
    session: Arc<Mutex<Session>>,
    on_change: Arc<dyn Fn() + Send + Sync>,
) -> io::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        listener.set_nonblocking(true)?;
        let listener = tokio::net::UnixListener::from_std(listener)?;
        loop {
            let (stream, _) = listener.accept().await?;
            let server = Server {
                commands: commands::commands(true),
                session: session.clone(),
                instructions: "Work on the documents the user has open. List them, read the paragraphs you need, then propose changes. The user reviews every change in the app; check the result with get_change_status.",
                on_change: on_change.clone(),
            };
            tokio::spawn(async move {
                // A client that fails or leaves only ends its own connection.
                if let Ok(running) = server.serve(stream).await {
                    let _ = running.waiting().await;
                }
            });
        }
    })
}

/// Connects stdin and stdout to the app until either side closes.
pub(crate) async fn relay(stream: tokio::net::UnixStream) -> io::Result<()> {
    let (mut from_app, mut to_app) = stream.into_split();
    tokio::spawn(async move {
        let _ = tokio::io::copy(&mut tokio::io::stdin(), &mut to_app).await;
        let _ = to_app.shutdown().await;
    });
    tokio::io::copy(&mut from_app, &mut tokio::io::stdout()).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine::Origin;
    use serde_json::{Value, json};
    use std::{
        io::{BufRead, BufReader, Write},
        sync::mpsc,
    };

    #[test]
    fn only_the_user_can_connect_and_only_one_app_serves() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run/s");
        let first = bind(&path).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&path), mode(path.parent().unwrap())), (0o600, 0o700));
        assert_eq!(bind(&path).unwrap_err().kind(), io::ErrorKind::AddrInUse);
        drop(first);
        bind(&path).expect("a stale socket is replaced");
    }

    #[test]
    fn clients_get_the_review_tools_and_the_app_hears_about_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run/s");
        let listener = bind(&path).unwrap();
        let session = Arc::new(Mutex::new(Session::new(Origin::User, true)));
        let (tx, changed) = mpsc::channel();
        std::thread::spawn(move || {
            serve(listener, session, Arc::new(move || tx.send(()).unwrap()))
        });

        let mut stream = UnixStream::connect(&path).unwrap();
        let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
        let mut send = |message: Value| writeln!(stream, "{message}").unwrap();
        let mut receive =
            || serde_json::from_str::<Value>(&lines.next().unwrap().unwrap()).unwrap();
        send(
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": { "name": "test", "version": "0" } } }),
        );
        receive();
        send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        send(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }));
        let tools = receive()["result"]["tools"].to_string();
        assert!(tools.contains("propose_changes") && !tools.contains("\"save\""));
        send(
            json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {
            "name": "replace_text",
            "arguments": { "doc_id": 9, "base_version": 0, "node": 1, "new_text": "x" } } }),
        );
        assert_eq!(receive()["result"]["isError"], true);
        changed
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
    }
}
