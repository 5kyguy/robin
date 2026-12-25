//! One Robin process. A second launch connects to the Unix socket and exits.
//! `robin --select <file>` sends that path to the running instance.

use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::error::{Error, Result};

/// The longest request line a client may send; anything past it is
/// dropped unread.
const MAX_REQ_BYTES: u64 = 64 * 1024;
/// How long the UI thread waits on a client that connected but stalls.
const READ_TIMEOUT: Duration = Duration::from_millis(200);

/// What a second process asked the running window to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    Raise,
    Open(PathBuf),
    Select(PathBuf),
}

pub struct Lock {
    listener: UnixListener,
    path: PathBuf,
}

impl Lock {
    /// Bind the socket. A live listener is left alone so a second launch
    /// can forward instead of stealing the name.
    pub fn acquire(path: &Path) -> Result<Self> {
        if path.exists() {
            if UnixStream::connect(path).is_ok() {
                return Err(Error::Message("robin is already running".into()));
            }
            let _ = std::fs::remove_file(path);
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
        }
        let listener = UnixListener::bind(path).map_err(|e| Error::io(path, e))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| Error::io(path, e))?;
        Ok(Self {
            listener,
            path: path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn poll(&self) -> Result<Option<Request>> {
        loop {
            match self.listener.accept() {
                Ok((mut stream, _)) => {
                    // The listener is nonblocking so the UI thread can poll;
                    // the accepted stream must still wait for the request.
                    // A short timeout and a size cap keep a stalled or
                    // oversized client from holding it up.
                    stream
                        .set_nonblocking(false)
                        .and_then(|()| stream.set_read_timeout(Some(READ_TIMEOUT)))
                        .map_err(|e| Error::io(&self.path, e))?;
                    let mut bytes = Vec::new();
                    if (&mut stream)
                        .take(MAX_REQ_BYTES)
                        .read_to_end(&mut bytes)
                        .is_err()
                    {
                        continue;
                    }
                    let buf = String::from_utf8_lossy(&bytes);
                    // A liveness probe connects and hangs up with no line.
                    if let Some(request) = parse_request(buf.lines().next().unwrap_or("")) {
                        return Ok(Some(request));
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => return Ok(None),
                Err(err) => return Err(Error::io(&self.path, err)),
            }
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// `$XDG_RUNTIME_DIR`, the per-user runtime directory. Unset or empty means
/// none: Robin never falls back to the shared `/tmp`.
pub fn runtime_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// `$XDG_RUNTIME_DIR/robin.sock`, or None without a runtime directory, when
/// every launch is its own window.
pub fn runtime_socket() -> Option<PathBuf> {
    runtime_dir().map(|base| base.join("robin.sock"))
}

/// `path` made absolute against the current directory, so the running
/// window, which has its own, reads it the same way.
pub fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

pub fn send(socket: &Path, request: &Request) -> Result<()> {
    let mut stream = UnixStream::connect(socket).map_err(|e| Error::io(socket, e))?;
    let line = match request {
        Request::Raise => "raise".to_string(),
        Request::Open(path) => format!("open {}", absolute(path).display()),
        Request::Select(path) => format!("select {}", absolute(path).display()),
    };
    writeln!(stream, "{line}").map_err(|e| Error::io(socket, e))?;
    stream
        .shutdown(std::net::Shutdown::Write)
        .map_err(|e| Error::io(socket, e))?;
    Ok(())
}

/// True when a running instance accepted the request.
pub fn forward(request: &Request) -> bool {
    runtime_socket().is_some_and(|sock| send(&sock, request).is_ok())
}

fn parse_request(line: &str) -> Option<Request> {
    let line = line.trim();
    if line == "raise" {
        return Some(Request::Raise);
    }
    if let Some(path) = line.strip_prefix("select ") {
        return Some(Request::Select(PathBuf::from(path)));
    }
    if let Some(path) = line.strip_prefix("open ") {
        return Some(Request::Open(PathBuf::from(path)));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_process_selects_a_file_in_the_first() {
        let path = std::env::temp_dir().join(format!("robin-sock-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let lock = Lock::acquire(&path).unwrap();
        assert!(lock.poll().unwrap().is_none());
        send(
            &path,
            &Request::Select(PathBuf::from("/home/sky/Pictures/dune-sunset-0412.jpg")),
        )
        .unwrap();
        let selected = lock.poll().unwrap().unwrap();
        assert_eq!(
            selected,
            Request::Select(PathBuf::from("/home/sky/Pictures/dune-sunset-0412.jpg"))
        );
        drop(lock);
        assert!(!path.exists());
    }

    #[test]
    fn a_live_socket_is_not_stolen() {
        let path = std::env::temp_dir().join(format!("robin-sock-live-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let lock = Lock::acquire(&path).unwrap();
        assert!(Lock::acquire(&path).is_err());
        send(&path, &Request::Raise).unwrap();
        assert_eq!(lock.poll().unwrap(), Some(Request::Raise));
        drop(lock);
    }

    #[test]
    fn a_relative_path_is_sent_absolute() {
        let path = std::env::temp_dir().join(format!("robin-sock-rel-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let lock = Lock::acquire(&path).unwrap();
        send(&path, &Request::Select(PathBuf::from("notes.txt"))).unwrap();
        let want = std::env::current_dir().unwrap().join("notes.txt");
        assert_eq!(lock.poll().unwrap(), Some(Request::Select(want)));
        drop(lock);
    }

    #[test]
    fn an_oversized_request_is_cut_at_the_cap() {
        let path = std::env::temp_dir().join(format!("robin-sock-big-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let lock = Lock::acquire(&path).unwrap();
        let mut stream = UnixStream::connect(&path).unwrap();
        let long = "x".repeat(MAX_REQ_BYTES as usize * 2);
        writeln!(stream, "open /{long}").unwrap();
        drop(stream);
        match lock.poll().unwrap() {
            Some(Request::Open(p)) => {
                assert!(p.as_os_str().len() < MAX_REQ_BYTES as usize)
            }
            other => panic!("{other:?}"),
        }
        drop(lock);
    }

    #[test]
    fn an_empty_or_unset_runtime_dir_means_no_socket() {
        let had = std::env::var_os("XDG_RUNTIME_DIR");
        std::env::set_var("XDG_RUNTIME_DIR", "");
        assert_eq!(runtime_socket(), None);
        assert!(!forward(&Request::Raise));
        std::env::remove_var("XDG_RUNTIME_DIR");
        assert_eq!(runtime_socket(), None);
        std::env::set_var("XDG_RUNTIME_DIR", "/run/user/1000");
        assert_eq!(
            runtime_socket(),
            Some(PathBuf::from("/run/user/1000/robin.sock"))
        );
        match had {
            Some(value) => std::env::set_var("XDG_RUNTIME_DIR", value),
            None => std::env::remove_var("XDG_RUNTIME_DIR"),
        }
    }
}
