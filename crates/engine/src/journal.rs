//! Keeps changes on disk, so that a crash does not lose what was not saved. They are ops for
//! documents and steps for workbooks.

use std::{
    fs::{self, DirBuilder, File, OpenOptions, TryLockError},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use model::EditError;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

/// Raise it when `Op`, the way codecs number paragraphs or what typing into cells does changes, so
/// that old journals are not replayed.
const FORMAT: u32 = 1;

/// How many windows can keep a journal of the same file.
const SLOTS: usize = 16;

#[derive(Debug, thiserror::Error)]
pub enum JournalError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Edit(#[from] EditError),
}

/// One line of the file.
#[derive(Serialize, Deserialize)]
enum Record<T> {
    Ops(Vec<T>),
    /// All changes so far are in a saved file. They stay, because later ops build on them.
    Saved,
}

/// The changes to one open document. The file is locked while this exists, and stays behind only
/// when it holds unsaved changes.
// shortcut: journals of files that were changed or never opened again stay, remove old ones when there is a settings store
pub struct Journal {
    path: PathBuf,
    file: File,
    unsaved: bool,
    failed: bool,
    error: Option<io::Error>,
}

impl Journal {
    /// The journal for a file with this content, and the ops that were not saved the last time.
    pub fn open<T: DeserializeOwned>(
        dir: &Path,
        file: &Path,
        content: &[u8],
    ) -> io::Result<(Self, Vec<T>)> {
        let mut hash = Sha256::new();
        hash.update(FORMAT.to_le_bytes());
        hash.update(Sha256::digest(file.as_os_str().as_encoded_bytes()));
        hash.update(content);
        let key: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();

        let mut builder = DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(dir)?;

        let slots = (0..SLOTS).map(|slot| dir.join(format!("{key}-{slot}.journal")));
        let mut free = None;
        for path in slots {
            if !path.exists() {
                free.get_or_insert(path);
                continue;
            }
            let Some(mut journal) = Self::lock(&path)? else {
                continue;
            };
            let ops = journal.load()?;
            if !ops.is_empty() {
                return Ok((journal, ops));
            }
            // Dropping it removes the file.
            drop(journal);
            free.get_or_insert(path);
        }
        let journal = free.map(|path| Self::lock(&path)).transpose()?.flatten();
        let journal = journal.ok_or_else(|| {
            io::Error::new(io::ErrorKind::ResourceBusy, "the file is open too often")
        })?;
        Ok((journal, Vec::new()))
    }

    /// `None` when another window uses it.
    fn lock(path: &Path) -> io::Result<Option<Self>> {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options.open(path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self {
                path: path.to_owned(),
                file,
                unsaved: false,
                failed: false,
                error: None,
            })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(e),
        }
    }

    /// All ops if some of them are unsaved. Leaves the file ready for more.
    fn load<T: DeserializeOwned>(&mut self) -> io::Result<Vec<T>> {
        // Until it is read, it may hold changes that must not be removed.
        self.unsaved = true;
        let mut bytes = Vec::new();
        self.file.read_to_end(&mut bytes)?;
        let (mut ops, mut end, mut unsaved) = (Vec::new(), 0, false);
        for line in bytes.split_inclusive(|b| *b == b'\n') {
            // A crash while writing leaves a last line without its end.
            let record = line.strip_suffix(b"\n").map(serde_json::from_slice);
            match record {
                Some(Ok(Record::Ops(more))) => {
                    ops.extend(more);
                    unsaved = true;
                }
                Some(Ok(Record::Saved)) => unsaved = false,
                _ => break,
            }
            end += line.len();
        }
        self.unsaved = unsaved;
        if !unsaved {
            return Ok(Vec::new());
        }
        self.file.set_len(end as u64)?;
        self.file.seek(SeekFrom::Start(end as u64))?;
        Ok(ops)
    }

    /// The line to append once the ops are applied.
    pub fn line<T: Serialize>(ops: &[T]) -> io::Result<Vec<u8>> {
        // Same bytes as `Record::Ops`, without copying the ops.
        #[derive(Serialize)]
        enum Line<'a, T> {
            Ops(&'a [T]),
        }
        Ok(serde_json::to_vec(&Line::Ops(ops))?)
    }

    // shortcut: not synced to the disk, so a power failure can lose the last seconds; sync in the background when that matters
    pub fn append(&mut self, line: io::Result<Vec<u8>>) {
        self.unsaved = true;
        self.write(line);
    }

    pub fn mark_saved(&mut self) {
        self.write(serde_json::to_vec(&Record::<()>::Saved).map_err(Into::into));
        // Also after a failed write: what the file holds is saved.
        self.unsaved = false;
    }

    /// After a failure nothing more is written, because later ops need the missing ones.
    fn write(&mut self, line: io::Result<Vec<u8>>) {
        if self.failed {
            return;
        }
        let written = line.and_then(|mut line| {
            line.push(b'\n');
            self.file.write_all(&line)
        });
        if let Err(e) = written {
            self.failed = true;
            self.error = Some(e);
        }
    }

    /// Why changes are no longer recorded. Told once.
    pub fn take_error(&mut self) -> Option<io::Error> {
        self.error.take()
    }

    /// Removes the file even if it holds unsaved changes.
    pub fn discard(mut self) {
        self.unsaved = false;
    }
}

impl Drop for Journal {
    fn drop(&mut self) {
        if !self.unsaved {
            // A file that stays is read and removed when the document is opened again.
            let _ = fs::remove_file(&self.path);
        }
    }
}
