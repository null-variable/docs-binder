//! Hands the files of a second launch to the app that is already running.

use std::{
    ffi::OsString,
    io::{self, Read, Write},
    net::Shutdown,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    time::Duration,
};

/// Tells a request without files from a connection that only checks whether the app runs.
const REQUEST: &[u8] = b"open";
const DONE: &[u8] = b"ok";
const LIMIT: u64 = 4 << 20;
const TIMEOUT: Duration = Duration::from_secs(5);

/// Separate from the AI clients' socket, so that they cannot open files.
pub fn path() -> io::Result<PathBuf> {
    Ok(mcp_server::socket::path()?.with_file_name("open.sock"))
}

/// Returns once the running app has taken the files.
pub fn send(path: &Path, files: &[PathBuf]) -> io::Result<()> {
    let mut stream = UnixStream::connect(path)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let mut message = REQUEST.to_vec();
    for file in files {
        // A path cannot contain a zero byte.
        message.push(0);
        message.extend(file.as_os_str().as_bytes());
    }
    stream.write_all(&message)?;
    stream.shutdown(Shutdown::Write)?;
    let mut answer = Vec::new();
    stream.take(DONE.len() as u64).read_to_end(&mut answer)?;
    if answer == DONE {
        Ok(())
    } else {
        Err(io::Error::other("the running app did not take the files"))
    }
}

/// Passes requests on until `open` returns false. Blocks, so give it its own thread.
pub fn serve(listener: &UnixListener, open: impl Fn(Vec<PathBuf>) -> bool) -> io::Result<()> {
    loop {
        let (mut stream, _) = listener.accept()?;
        // A launch that fails or stalls only loses its own request.
        let Ok(Some(files)) = receive(&stream) else {
            continue;
        };
        if !open(files) {
            return Ok(());
        }
        let _ = stream.write_all(DONE);
    }
}

fn receive(stream: &UnixStream) -> io::Result<Option<Vec<PathBuf>>> {
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let mut message = Vec::new();
    stream.take(LIMIT + 1).read_to_end(&mut message)?;
    if message.len() as u64 > LIMIT {
        return Ok(None);
    }
    let mut parts = message.split(|byte| *byte == 0);
    if parts.next() != Some(REQUEST) {
        return Ok(None);
    }
    let files = parts.map(|part| OsString::from_vec(part.to_vec()).into());
    Ok(Some(files.collect()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn a_second_launch_hands_over_its_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run/s");
        let listener = mcp_server::socket::bind(&path).unwrap();
        let (tx, requests) = mpsc::channel();
        std::thread::spawn(move || serve(&listener, |files| tx.send(files).is_ok()));

        // Checking whether an app runs is not a request.
        assert!(mcp_server::socket::bind(&path).is_err());
        let files = ["/a b/한글.docx", "/two\nlines.docx"].map(PathBuf::from);
        send(&path, &files).unwrap();
        assert_eq!(requests.recv().unwrap(), files);
        send(&path, &[]).unwrap();
        assert!(requests.recv().unwrap().is_empty());

        // An app that is quitting takes nothing, so the caller must open the files itself.
        drop(requests);
        assert!(send(&path, &files).is_err());
    }
}
