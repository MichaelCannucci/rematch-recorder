//! Polling `tail -F`: follows a file across rename-and-recreate rotation
//! (what Unreal does to `Runtime.log` on every game launch).

use std::fs::{self, File};
use std::io::{self, ErrorKind, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq, Eq)]
pub enum TailItem {
    Line(String),
    /// The file was replaced or truncated; lines after this come from the new one.
    Rotated,
}

pub struct Tailer {
    path: PathBuf,
    file: Option<File>,
    ino: u64,
    pos: u64,
    partial: Vec<u8>,
}

impl Tailer {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Tailer { path: path.into(), file: None, ino: 0, pos: 0, partial: Vec::new() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Opens the file if it exists and returns its current complete lines,
    /// leaving the tailer positioned at the end.
    pub fn open_existing(&mut self) -> io::Result<Vec<String>> {
        let mut items = Vec::new();
        if let Some(f) = open_if_exists(&self.path)? {
            self.attach(f)?;
            self.drain(&mut items)?;
        }
        Ok(items
            .into_iter()
            .filter_map(|i| match i {
                TailItem::Line(l) => Some(l),
                TailItem::Rotated => None,
            })
            .collect())
    }

    pub fn poll(&mut self) -> io::Result<Vec<TailItem>> {
        let mut out = Vec::new();
        if self.file.is_some() {
            self.drain(&mut out)?;
            let replaced = match fs::metadata(&self.path) {
                Ok(m) => m.ino() != self.ino || m.len() < self.pos,
                Err(e) if e.kind() == ErrorKind::NotFound => true,
                Err(e) => return Err(e),
            };
            if !replaced {
                return Ok(out);
            }
            self.flush_partial(&mut out);
            self.file = None;
            out.push(TailItem::Rotated);
        }
        if let Some(f) = open_if_exists(&self.path)? {
            self.attach(f)?;
            self.drain(&mut out)?;
        }
        Ok(out)
    }

    fn attach(&mut self, f: File) -> io::Result<()> {
        self.ino = f.metadata()?.ino();
        self.pos = 0;
        self.partial.clear();
        self.file = Some(f);
        Ok(())
    }

    fn drain(&mut self, out: &mut Vec<TailItem>) -> io::Result<()> {
        let Some(f) = self.file.as_mut() else { return Ok(()) };
        let mut buf = Vec::new();
        self.pos += f.read_to_end(&mut buf)? as u64;
        let mut rest = buf.as_slice();
        while let Some(nl) = rest.iter().position(|&b| b == b'\n') {
            self.partial.extend_from_slice(&rest[..nl]);
            out.push(TailItem::Line(take_line(&mut self.partial)));
            rest = &rest[nl + 1..];
        }
        self.partial.extend_from_slice(rest);
        Ok(())
    }

    /// A rotated-away file won't get its last newline, so emit what is left.
    fn flush_partial(&mut self, out: &mut Vec<TailItem>) {
        if !self.partial.is_empty() {
            out.push(TailItem::Line(take_line(&mut self.partial)));
        }
    }
}

fn take_line(buf: &mut Vec<u8>) -> String {
    let line = String::from_utf8_lossy(buf).trim_end_matches('\r').to_string();
    buf.clear();
    line
}

fn open_if_exists(path: &Path) -> io::Result<Option<File>> {
    match File::open(path) {
        Ok(f) => Ok(Some(f)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn lines(items: Vec<TailItem>) -> Vec<String> {
        items
            .into_iter()
            .map(|i| match i {
                TailItem::Line(l) => l,
                TailItem::Rotated => "<rotated>".into(),
            })
            .collect()
    }

    fn append(path: &Path, s: &str) {
        let mut f = fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
        f.write_all(s.as_bytes()).unwrap();
    }

    #[test]
    fn follows_appends_and_partial_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Runtime.log");
        append(&path, "\u{feff}old 1\r\nold 2\r\n");

        let mut t = Tailer::new(&path);
        assert_eq!(t.open_existing().unwrap(), ["\u{feff}old 1", "old 2"]);
        assert!(t.poll().unwrap().is_empty());

        append(&path, "new 1\r\nhal");
        assert_eq!(lines(t.poll().unwrap()), ["new 1"]);
        append(&path, "f\nnext\n");
        assert_eq!(lines(t.poll().unwrap()), ["half", "next"]);
    }

    #[test]
    fn waits_for_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Runtime.log");
        let mut t = Tailer::new(&path);
        assert!(t.open_existing().unwrap().is_empty());
        assert!(t.poll().unwrap().is_empty());
        append(&path, "first\n");
        assert_eq!(lines(t.poll().unwrap()), ["first"]);
    }

    #[test]
    fn survives_rename_and_recreate() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Runtime.log");
        append(&path, "a\n");
        let mut t = Tailer::new(&path);
        t.open_existing().unwrap();

        // Last words of the old log, then the game renames it away.
        append(&path, "b\nunterminated");
        fs::rename(&path, dir.path().join("Runtime-backup.log")).unwrap();
        assert_eq!(lines(t.poll().unwrap()), ["b", "unterminated", "<rotated>"]);
        assert!(t.poll().unwrap().is_empty());

        append(&path, "fresh\n");
        assert_eq!(lines(t.poll().unwrap()), ["fresh"]);
    }

    #[test]
    fn detects_replacement_between_polls() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Runtime.log");
        append(&path, "a\n");
        let mut t = Tailer::new(&path);
        t.open_existing().unwrap();

        fs::rename(&path, dir.path().join("Runtime-backup.log")).unwrap();
        append(&path, "new\n");
        assert_eq!(lines(t.poll().unwrap()), ["<rotated>", "new"]);
    }

    #[test]
    fn detects_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Runtime.log");
        append(&path, "a long first line\n");
        let mut t = Tailer::new(&path);
        t.open_existing().unwrap();

        fs::write(&path, "x\n").unwrap();
        assert_eq!(lines(t.poll().unwrap()), ["<rotated>", "x"]);
    }
}
