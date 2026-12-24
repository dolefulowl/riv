//! One window for all clicks: a second launch passes its paths to the first and exits.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

/// While it is held, no other launch is handing its paths over.
/// Two quick clicks must not open two windows.
pub fn lock(dir: &Path) -> std::io::Result<File> {
    let lock = File::create(dir.join("riv.lock"))?;
    lock.lock()?;
    Ok(lock)
}

/// None: an open window took the paths. Otherwise we open the window and listen on the socket.
pub fn hand_over(dir: &Path, paths: &[PathBuf]) -> std::io::Result<Option<UnixListener>> {
    let _lock = lock(dir)?;
    let sock = dir.join("riv.sock");
    if send(&sock, paths).is_ok() {
        return Ok(None);
    }
    // Nobody answered: the socket was left by a closed window.
    let _ = fs::remove_file(&sock);
    UnixListener::bind(&sock).map(Some)
}

fn send(sock: &Path, paths: &[PathBuf]) -> std::io::Result<()> {
    let mut s = UnixStream::connect(sock)?;
    s.set_read_timeout(Some(Duration::from_secs(2)))?;
    // File names cannot contain a zero byte, so it is a safe separator.
    s.write_all(&paths.iter().map(|p| p.as_os_str().as_bytes()).collect::<Vec<_>>().join(&0))?;
    s.shutdown(Shutdown::Write)?;
    s.read_exact(&mut [0])
}

/// Answers at once and only queues the paths: a slow folder must not make the next launch time out.
pub fn serve(listener: UnixListener) -> Receiver<Vec<PathBuf>> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        for mut s in listener.incoming().flatten() {
            let mut buf = Vec::new();
            let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
            if s.read_to_end(&mut buf).is_err() || buf.is_empty() {
                continue;
            }
            let paths = buf.split(|&b| b == 0).map(|p| OsString::from_vec(p.to_vec()).into()).collect();
            if tx.send(paths).is_err() {
                return;
            }
            // Only now: an answered click is always in the queue.
            let _ = s.write_all(&[1]);
        }
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_launch_reaches_first_window() {
        let dir = std::env::temp_dir().join(format!("riv-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        // A socket without an owner does no harm.
        drop(UnixListener::bind(dir.join("riv.sock")).unwrap());
        let paths = vec![PathBuf::from("/a b/фото\n1.jpg"), PathBuf::from("/$(x)/2.png")];
        let l = hand_over(&dir, &paths).unwrap().expect("the first launch opens a window");
        let rx = serve(l);
        // The answer must not depend on whether anybody reads the queue.
        for _ in 0..3 {
            assert!(hand_over(&dir, &paths).unwrap().is_none());
            assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), paths);
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}
