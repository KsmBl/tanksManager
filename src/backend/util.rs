//! Small helpers shared by the readers.

use std::ffi::OsStr;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// A small file as trimmed text; undecodable bytes are replaced.
pub fn read(path: &str) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    Some(String::from_utf8_lossy(&bytes).trim().to_string())
}

pub fn read_or_empty(path: &str) -> String {
    read(path).unwrap_or_default()
}

/// Reads the small files of /proc into one buffer that is kept.
///
/// `std::fs::read` asks for the size, which is always 0 there, probes with a
/// short read and reads on until nothing comes: five system calls or so per
/// file. With thousands of files a second most of the time went there. These
/// files come whole, so an answer shorter than the buffer is all there is.
pub struct ProcReader(Vec<u8>);

impl Default for ProcReader {
    fn default() -> Self {
        ProcReader(vec![0; 4096])
    }
}

impl ProcReader {
    pub fn read(&mut self, path: &str) -> std::io::Result<&[u8]> {
        let mut file = std::fs::File::open(path)?;
        let mut len = 0;
        loop {
            let room = self.0.len() - len;
            let got = file.read(&mut self.0[len..])?;
            len += got;
            if got < room {
                return Ok(&self.0[..len]);
            }
            self.0.resize(self.0.len() * 2, 0);
        }
    }
}

/// The first whitespace-separated token as a number.
pub fn read_int(path: &str) -> Option<i64> {
    read(path)?.split_whitespace().next()?.parse().ok()
}

/// Directory entries by name, sorted; empty when it cannot be read.
pub fn list_dir(path: &str) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(path)
        .map(|dir| {
            dir.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

pub fn exists(path: &str) -> bool {
    std::path::Path::new(path).exists()
}

/// The last component of a path, after following symlinks.
pub fn real_basename(path: &str) -> Option<String> {
    let real = std::fs::canonicalize(path).ok()?;
    Some(real.file_name()?.to_string_lossy().into_owned())
}

pub fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from)
}

pub fn is_executable(path: &std::path::Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

pub fn which(tool: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(tool))
        .find(|p| is_executable(p))
}

pub struct Output {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Run a tool to completion, killing it when it takes longer than `timeout`.
pub fn run<S: AsRef<OsStr>>(tool: &str, args: &[S], timeout: Duration) -> Result<Output, String> {
    let mut child = Command::new(tool)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{tool}: {e}"))?;
    // Both pipes are drained from threads, or a chatty tool would block on a
    // full pipe and look like a hung one.
    fn drain(mut pipe: impl Read + Send + 'static) -> std::thread::JoinHandle<String> {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            String::from_utf8_lossy(&buf).into_owned()
        })
    }
    let out = drain(child.stdout.take().unwrap());
    let err = drain(child.stderr.take().unwrap());
    let deadline = Instant::now() + timeout;
    let mut nap = Duration::from_millis(1);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(nap);
                nap = (nap * 2).min(Duration::from_millis(20));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{tool} timed out."));
            }
            Err(e) => return Err(format!("{tool}: {e}")),
        }
    };
    Ok(Output {
        ok: status.success(),
        stdout: out.join().unwrap_or_default(),
        stderr: err.join().unwrap_or_default(),
    })
}

/// "needs attention" -> "Needs Attention"
pub fn title_case(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut start = true;
    for c in text.chars() {
        if start {
            out.extend(c.to_uppercase());
        } else {
            out.extend(c.to_lowercase());
        }
        start = !c.is_alphabetic();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::testing::Tree;

    #[test]
    fn the_reader_grows_and_forgets_the_file_before() {
        let tree = Tree::new();
        let mut reader = ProcReader::default();
        for len in [0, 4095, 4096, 4097, 20000, 3] {
            let path = tree.write("file", &"x".repeat(len));
            assert_eq!(reader.read(&path).unwrap().len(), len);
        }
        assert!(reader.read(&tree.path("none")).is_err());
    }
}
