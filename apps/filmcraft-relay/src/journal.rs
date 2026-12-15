//! What the room has on disk: the document it started from, then every change it ordered.
//!
//! A change is written here before anyone is told it was ordered. A room that ends without warning (killed, the
//! machine goes down) is taken up again from this file as the room it was, so a person who comes back is sent what
//! they missed and nothing the room confirmed is lost.
//!
//! One JSON value per line: a [`Kept::Room`] first, then what happened since.

use filmcraft_collab::room::{Kept, Snapshot};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};

/// Past this much text after its first line, the journal starts over from the document as it is.
const STARTS_OVER: u64 = 32 << 20;

/// A line longer than this is not one this program wrote.
const MAX_LINE: u64 = 512 << 20;

pub struct Journal {
    path: PathBuf,
    /// Open at its end; `None` when nothing can be written any more, or nothing was yet.
    file: Option<File>,
    len: u64,
    starts_over: u64,
}

impl Journal {
    pub fn new(path: PathBuf) -> Self {
        Self { path, file: None, len: 0, starts_over: STARTS_OVER }
    }

    /// Where a relay started by hand keeps the room it opens at `port`.
    pub fn usual_place(port: u16) -> Option<PathBuf> {
        let set = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
        let state = set("XDG_STATE_HOME").or_else(|| set("LOCALAPPDATA")).or_else(|| set("HOME").map(|home| home.join(".local/state")))?;
        Some(state.join("filmcraft-relay").join(format!("room-{port}.journal")))
    }

    /// The room in the file, if there is one, and what happened in it since it was written down.
    pub fn read(&self) -> Result<Option<(Snapshot, Vec<Kept>)>, String> {
        let file = match File::open(&self.path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.to_string()),
        };
        let mut reader = BufReader::new(file);
        let (mut room, mut since) = (None, Vec::new());
        for number in 1.. {
            let mut line = String::new();
            let read = (&mut reader).take(MAX_LINE).read_line(&mut line).map_err(|e| e.to_string())?;
            // a last line cut short was being written when the room ended: nobody was told of it
            if read == 0 || !line.ends_with('\n') {
                break;
            }
            match (serde_json::from_str(&line).map_err(|e| format!("line {number}: {e}"))?, &room) {
                (Kept::Room(snapshot), None) => room = Some(snapshot),
                (Kept::Room(_), Some(_)) | (_, None) => return Err(format!("line {number} is out of place")),
                (kept, Some(_)) => since.push(kept),
            }
        }
        Ok(room.map(|room| (room, since)))
    }

    /// Write `kept` down. When this returns `Ok` it is on the disk, not only on its way there.
    pub fn keep(&mut self, kept: &Kept) -> Result<(), String> {
        let mut line = serde_json::to_string(kept).map_err(|e| e.to_string())?;
        line.push('\n');
        if matches!(kept, Kept::Room(_)) {
            return self.start(&line).map_err(|e| e.to_string());
        }
        let Some(file) = &mut self.file else { return Err("the room's journal is not open".into()) };
        if let Err(e) = file.write_all(line.as_bytes()).and_then(|()| file.sync_data()) {
            // half a line would make what comes after it unreadable: the file goes back to how it was
            if file.set_len(self.len).is_err() {
                self.file = None;
            }
            return Err(e.to_string());
        }
        self.len += line.len() as u64;
        Ok(())
    }

    /// Replace the file by one that has only `line`: at every moment one of the two is there, whole.
    fn start(&mut self, line: &str) -> std::io::Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let part = self.path.with_extension("part");
        let mut options = File::options();
        options.create(true).write(true).truncate(true);
        // the project, for the account the room runs as only
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&part)?;
        file.write_all(line.as_bytes())?;
        file.sync_all()?;
        drop(file);
        self.file = None;
        let replaced = std::fs::rename(&part, &self.path).and_then(|()| sync_folder(&self.path));
        let file = File::options().append(true).open(&self.path)?;
        self.len = file.metadata()?.len();
        self.file = Some(file);
        replaced?;
        self.starts_over = self.len + STARTS_OVER;
        Ok(())
    }

    /// The file has grown enough to start over from the document as it is.
    pub fn is_long(&self) -> bool {
        self.file.is_some() && self.len > self.starts_over
    }

    /// Starting over failed: go on with the file as it is, and try again later.
    pub fn put_off(&mut self) {
        self.starts_over = self.len + STARTS_OVER;
    }

    /// The room is over: nobody will come back to it.
    pub fn remove(&mut self) {
        self.file = None;
        let _ = std::fs::remove_file(&self.path);
    }

    /// Keep a file that cannot be read out of the way instead of writing over it; where it is now.
    pub fn set_aside(&self) -> Option<PathBuf> {
        let aside = self.path.with_extension("unreadable");
        std::fs::rename(&self.path, &aside).is_ok().then_some(aside)
    }
}

/// A file that was renamed is at its new name after a power cut once its folder is on the disk too.
#[cfg(unix)]
fn sync_folder(path: &Path) -> std::io::Result<()> {
    path.parent().map_or(Ok(()), |dir| File::open(dir)?.sync_all())
}

#[cfg(not(unix))]
fn sync_folder(_: &Path) -> std::io::Result<()> {
    Ok(())
}
