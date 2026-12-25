//! One Robin process. A second launch connects to the Unix socket and exits.
//! `robin --select <file>` sends that path to the running instance.

use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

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
                    stream
                        .set_nonblocking(false)
                        .map_err(|e| Error::io(&self.path, e))?;
                    let mut buf = String::new();
                    stream
                        .read_to_string(&mut buf)
                        .map_err(|e| Error::io(&self.path, e))?;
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

pub fn runtime_socket() -> PathBuf {
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("robin.sock")
}

pub fn send(socket: &Path, request: &Request) -> Result<()> {
    let mut stream = UnixStream::connect(socket).map_err(|e| Error::io(socket, e))?;
    let line = match request {
        Request::Raise => "raise".to_string(),
        Request::Open(path) => format!("open {}", path.display()),
        Request::Select(path) => format!("select {}", path.display()),
    };
    writeln!(stream, "{line}").map_err(|e| Error::io(socket, e))?;
    stream
        .shutdown(std::net::Shutdown::Write)
        .map_err(|e| Error::io(socket, e))?;
    Ok(())
}

/// True when a running instance accepted the request.
pub fn forward(request: &Request) -> bool {
    send(&runtime_socket(), request).is_ok()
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
}
