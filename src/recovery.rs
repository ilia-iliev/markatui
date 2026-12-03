//! The recovery history: whole copies of the document kept apart from undo, so that text
//! lost to a slip — a cut, a section deleted, a selection typed over, a Replace All — can
//! be had back long after undo has forgotten it, saved or not.
//!
//! The editor hands over its checkpoints; the markdown and the disk are a thread's of its
//! own, so typing never waits on either. The copies live in the state directory, a private
//! folder to a document, and the oldest go once there are too many of them.

use crate::editor::Checkpoint;
use crate::storage;

use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How many checkpoints may wait to be written. Past this a periodic one gives way to one
/// taken before an edit, so that a slow disk never loses the copy that matters.
const QUEUE_LIMIT: usize = 8;
/// How many copies of one document are kept.
const DOCUMENT_LIMIT: usize = 100;
/// How much the copies of every document may take on disk between them.
const DISK_LIMIT: u64 = 64 * 1024 * 1024;
/// The note in each folder saying which document its copies are of.
const DOCUMENT_NOTE: &str = "document";

/// The writer of one document's history, and the thread it writes on.
pub struct Recovery {
    store: Option<Store>,
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct Shared {
    queue: Mutex<Queue>,
    ready: Condvar,
}

#[derive(Default)]
struct Queue {
    waiting: VecDeque<Checkpoint>,
    closed: bool,
}

impl Recovery {
    /// The history of `document`. Where there is no state directory to keep it in, there
    /// is no history, and checkpoints are let go.
    pub fn start(document: &Path) -> Self {
        let store = storage::recovery_dir().map(|root| Store::new(root, document));
        let shared = Arc::new(Shared::default());
        let worker = store.clone().map(|store| {
            let shared = shared.clone();
            thread::spawn(move || shared.work(&store))
        });
        Recovery { store, shared, worker }
    }

    pub fn send(&self, checkpoint: Checkpoint) {
        if self.worker.is_none() {
            return;
        }
        self.shared.queue.lock().expect("the queue lock").push(checkpoint);
        self.shared.ready.notify_one();
    }

    /// The copies kept of the document, newest first.
    pub fn versions(&self) -> Vec<Version> {
        self.store.as_ref().map(Store::versions).unwrap_or_default()
    }
}

/// Whatever is still waiting is written before the editor goes.
impl Drop for Recovery {
    fn drop(&mut self) {
        self.shared.queue.lock().expect("the queue lock").closed = true;
        self.shared.ready.notify_one();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Shared {
    fn work(&self, store: &Store) {
        while let Some(checkpoint) = self.next() {
            if let Err(error) = store.write(&checkpoint) {
                eprintln!("markatui: recovery: {error}");
            }
        }
    }

    fn next(&self) -> Option<Checkpoint> {
        let mut queue = self.queue.lock().expect("the queue lock");
        loop {
            if let Some(checkpoint) = queue.waiting.pop_front() {
                return Some(checkpoint);
            }
            if queue.closed {
                return None;
            }
            queue = self.ready.wait(queue).expect("the queue lock");
        }
    }
}

impl Queue {
    /// Add a checkpoint without ever waiting. A full queue makes room by letting the
    /// oldest periodic checkpoint go; one full of checkpoints taken before edits lets a
    /// periodic one go unwritten, and only an edit's own pushes out the oldest of them.
    fn push(&mut self, checkpoint: Checkpoint) {
        if self.waiting.len() >= QUEUE_LIMIT {
            match self.waiting.iter().position(|waiting| !waiting.urgent()) {
                Some(periodic) => drop(self.waiting.remove(periodic)),
                None if !checkpoint.urgent() => return,
                None => {
                    eprintln!("markatui: recovery: too far behind, an older copy was dropped");
                    self.waiting.pop_front();
                }
            }
        }
        self.waiting.push_back(checkpoint);
    }
}

/// One document's folder of copies.
#[derive(Clone)]
pub struct Store {
    root: PathBuf,
    folder: PathBuf,
    document: PathBuf,
}

/// One copy of the document, as it stands on disk.
pub struct Version {
    path: PathBuf,
    saved: SystemTime,
    urgent: bool,
    fingerprint: u64,
}

impl Store {
    pub fn new(root: PathBuf, document: &Path) -> Self {
        let name = format!("{:016x}", fingerprint(document.as_os_str().as_encoded_bytes()));
        Store { folder: root.join(name), root, document: document.to_path_buf() }
    }

    /// Write the checkpoint out, unless it says nothing or says what a copy already does.
    fn write(&self, checkpoint: &Checkpoint) -> io::Result<()> {
        let source = checkpoint.source();
        let fingerprint = fingerprint(source.as_bytes());
        if source.trim().is_empty()
            || self.versions().iter().any(|version| version.fingerprint == fingerprint)
        {
            return Ok(());
        }
        self.prepare()?;
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        let kind = if checkpoint.urgent() { "edit" } else { "idle" };
        let name = format!("{nanos}-{fingerprint:016x}-{kind}.md");
        storage::write_atomic(&self.folder.join(name), source.as_bytes())?;
        self.prune()
    }

    /// The folder, readable by the writer alone, with a note of which document it is for.
    fn prepare(&self) -> io::Result<()> {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&self.folder)?;
        let note = self.folder.join(DOCUMENT_NOTE);
        if !note.exists() {
            fs::write(note, self.document.as_os_str().as_encoded_bytes())?;
        }
        Ok(())
    }

    /// The copies of this document, newest first.
    pub fn versions(&self) -> Vec<Version> {
        versions_in(&self.folder)
    }

    /// Past the limit for this document the oldest copies go, and past the limit for all
    /// of them together the oldest anywhere.
    fn prune(&self) -> io::Result<()> {
        for version in self.versions().iter().skip(DOCUMENT_LIMIT) {
            fs::remove_file(&version.path)?;
        }
        let mut every: Vec<Version> = fs::read_dir(&self.root)?
            .flatten()
            .flat_map(|entry| versions_in(&entry.path()))
            .collect();
        every.sort_by_key(|version| std::cmp::Reverse(version.saved));
        let mut total = 0;
        for version in every {
            total += fs::metadata(&version.path)?.len();
            if total > DISK_LIMIT {
                fs::remove_file(&version.path)?;
            }
        }
        Ok(())
    }
}

impl Version {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn text(&self) -> io::Result<String> {
        fs::read_to_string(&self.path)
    }

    pub fn age(&self) -> Duration {
        self.saved.elapsed().unwrap_or_default()
    }

    /// Whether it was kept just before an edit, rather than in a pause.
    pub fn urgent(&self) -> bool {
        self.urgent
    }

    /// A copy's name is when it was kept, what is in it, and why:
    /// `1764770000000000000-0123456789abcdef-edit.md`, the time in nanoseconds so that two
    /// copies never share one.
    fn read(path: PathBuf) -> Option<Version> {
        let name = path.file_name()?.to_str()?.strip_suffix(".md")?;
        let mut parts = name.splitn(3, '-');
        let nanos = parts.next()?.parse().ok()?;
        let fingerprint = u64::from_str_radix(parts.next()?, 16).ok()?;
        let urgent = parts.next()? == "edit";
        let saved = UNIX_EPOCH + Duration::from_nanos(nanos);
        Some(Version { path, saved, urgent, fingerprint })
    }
}

fn versions_in(folder: &Path) -> Vec<Version> {
    let Ok(entries) = fs::read_dir(folder) else {
        return Vec::new();
    };
    let mut versions: Vec<Version> =
        entries.flatten().filter_map(|entry| Version::read(entry.path())).collect();
    versions.sort_by_key(|version| std::cmp::Reverse(version.saved));
    versions
}

/// FNV-1a: stable from one build to the next, which the standard hasher does not promise,
/// and the folder names and duplicates are found by it across runs.
fn fingerprint(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor::Editor;

    /// A directory of the test's own, holding the document the checkpoints are of.
    fn directory(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("markatui-recovery-{name}-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        directory
    }

    /// A checkpoint of `source`, as an editor holding it would take one.
    fn checkpoint(directory: &Path, source: &str, urgent: bool) -> Checkpoint {
        let path = directory.join("post.md");
        fs::write(&path, source).unwrap();
        let mut editor = Editor::open(&path);
        match urgent {
            true => editor.keep_before_edit(),
            false => editor.checkpoint(),
        }
        editor.take_checkpoints().pop().unwrap()
    }

    fn texts(store: &Store) -> Vec<String> {
        store.versions().iter().map(|version| version.text().unwrap()).collect()
    }

    #[test]
    fn keeps_a_copy_once_and_nothing_for_an_empty_document() {
        let directory = directory("duplicates");
        let store = Store::new(directory.join("recovery"), &directory.join("post.md"));

        store.write(&checkpoint(&directory, "one", true)).unwrap();
        store.write(&checkpoint(&directory, "one", false)).unwrap();
        store.write(&checkpoint(&directory, "  \n", true)).unwrap();
        store.write(&checkpoint(&directory, "two", false)).unwrap();

        assert_eq!(texts(&store), ["two", "one"]);
        assert!(!store.versions()[0].urgent());
        assert!(store.versions()[1].urgent());
        fs::remove_dir_all(directory).unwrap();
    }

    /// The folder is the writer's alone: the copies are of their text.
    #[test]
    fn keeps_the_copies_where_only_the_writer_can_read_them() {
        use std::os::unix::fs::PermissionsExt;
        let directory = directory("private");
        let store = Store::new(directory.join("recovery"), &directory.join("post.md"));
        store.write(&checkpoint(&directory, "one", true)).unwrap();

        let mode = fs::metadata(&store.folder).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn lets_the_oldest_copies_go_past_the_limit() {
        let directory = directory("limit");
        let store = Store::new(directory.join("recovery"), &directory.join("post.md"));
        for number in 0..=DOCUMENT_LIMIT {
            store.write(&checkpoint(&directory, &number.to_string(), false)).unwrap();
        }

        let texts = texts(&store);
        assert_eq!(texts.len(), DOCUMENT_LIMIT);
        assert_eq!(texts.first().unwrap(), &DOCUMENT_LIMIT.to_string());
        assert_eq!(texts.last().unwrap(), "1");
        fs::remove_dir_all(directory).unwrap();
    }

    /// A full queue gives up a checkpoint taken in a pause before one taken before an
    /// edit, and never waits.
    #[test]
    fn makes_room_for_a_copy_taken_before_an_edit() {
        let directory = directory("queue");
        let mut queue = Queue::default();
        for _ in 0..QUEUE_LIMIT {
            queue.push(checkpoint(&directory, "pause", false));
        }
        queue.push(checkpoint(&directory, "edit", true));
        assert_eq!(queue.waiting.len(), QUEUE_LIMIT);
        assert!(queue.waiting.back().unwrap().urgent());

        let mut queue = Queue::default();
        for _ in 0..QUEUE_LIMIT {
            queue.push(checkpoint(&directory, "edit", true));
        }
        queue.push(checkpoint(&directory, "pause", false));
        assert!(queue.waiting.iter().all(Checkpoint::urgent));
        fs::remove_dir_all(directory).unwrap();
    }

    /// What is still waiting when the editor goes is written before it does.
    #[test]
    fn writes_what_is_waiting_before_it_goes() {
        let directory = directory("worker");
        let document = directory.join("post.md");
        let recovery = Recovery::start(&document);
        recovery.send(checkpoint(&directory, "kept", true));
        drop(recovery);

        assert_eq!(Recovery::start(&document).versions()[0].text().unwrap(), "kept");
        fs::remove_dir_all(directory).unwrap();
    }
}
