//! Transactions, undo/redo and reviewable change sets over immutable snapshots.

mod journal;

use std::{collections::BTreeMap, io, sync::Arc};

pub use journal::{Journal, JournalError};
use model::{Document, EditError, NodeId, Op};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    User,
    Cli,
    Mcp { client: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transaction {
    pub ops: Vec<Op>,
    pub origin: Origin,
    pub base_version: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CommitError {
    #[error("version {version} is current; paragraphs changed since the base version: {nodes:?}")]
    Conflict { version: u64, nodes: Vec<NodeId> },
    #[error("base version {base} is newer than the current version {version}")]
    FutureVersion { base: u64, version: u64 },
    #[error(transparent)]
    Edit(#[from] EditError),
    #[error("no pending change set {0}")]
    NoSuchChangeSet(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeStatus {
    Pending,
    Accepted,
    Rejected,
}

#[derive(Debug, Clone)]
pub struct ChangeSet {
    pub description: String,
    pub transaction: Transaction,
    pub status: ChangeStatus,
}

struct Step {
    ops: Vec<Op>,
    origin: Origin,
}

/// Owns one open document.
pub struct Store {
    current: Arc<Document>,
    undo: Vec<Step>,
    redo: Vec<Step>,
    /// Version at which each paragraph last changed.
    touched: BTreeMap<NodeId, u64>,
    change_sets: BTreeMap<u64, ChangeSet>,
    last_id: NodeId,
    journal: Option<Journal>,
}

impl Store {
    pub fn new(document: Document) -> Self {
        Self {
            last_id: document.last_id(),
            current: Arc::new(document),
            undo: Vec::new(),
            redo: Vec::new(),
            touched: BTreeMap::new(),
            change_sets: BTreeMap::new(),
            journal: None,
        }
    }

    /// Applies what a journal kept as one undo step, and records further changes in it.
    /// Call it before any edit. Returns whether the document changed.
    pub fn recover(&mut self, journal: Journal, ops: Vec<Op>) -> Result<bool, JournalError> {
        let last = ops.iter().flat_map(Op::nodes).max();
        let before = self.current.clone();
        let inverse = self.run(ops)?;
        self.last_id = self.last_id.max(last.unwrap_or_default());
        self.journal = Some(journal);
        let changed = self.current.blocks != before.blocks;
        if changed {
            self.undo.push(Step {
                ops: inverse,
                origin: Origin::User,
            });
        } else {
            self.current = before;
            self.touched.clear();
        }
        Ok(changed)
    }

    /// Call it when the current state is in a saved file.
    pub fn mark_saved(&mut self) {
        if let Some(journal) = &mut self.journal {
            journal.mark_saved();
        }
    }

    /// Gives up unsaved changes, so that they are not recovered later.
    pub fn discard_journal(&mut self) {
        if let Some(journal) = self.journal.take() {
            journal.discard();
        }
    }

    /// Why changes are no longer recorded. Told once.
    pub fn take_journal_error(&mut self) -> Option<io::Error> {
        self.journal.as_mut()?.take_error()
    }

    pub fn snapshot(&self) -> Arc<Document> {
        self.current.clone()
    }

    /// An id for a new paragraph. Ids of removed paragraphs are never used again.
    pub fn new_id(&mut self) -> NodeId {
        self.last_id.0 += 1;
        self.last_id
    }

    /// Commits all ops or none and returns the new version.
    pub fn commit(&mut self, tx: Transaction) -> Result<u64, CommitError> {
        self.check_base(&tx)?;
        let ops = self.run(tx.ops)?;
        self.undo.push(Step {
            ops,
            origin: tx.origin,
        });
        self.redo.clear();
        Ok(self.current.version)
    }

    /// Commits like `commit`, but as part of the last undo step, so typing undoes in groups.
    pub fn extend(&mut self, tx: Transaction) -> Result<u64, CommitError> {
        let Some(mut step) = self.undo.pop_if(|step| step.origin == tx.origin) else {
            return self.commit(tx);
        };
        let result = self.commit(tx);
        if result.is_ok()
            && let Some(mut newer) = self.undo.pop()
        {
            let text_only = |ops: &[Op]| ops.iter().all(|op| matches!(op, Op::SetInlines { .. }));
            if text_only(&step.ops) && text_only(&newer.ops) {
                // The older op already restores its whole paragraph, so long typing stays small.
                let old: Vec<NodeId> = step.ops.iter().flat_map(Op::nodes).collect();
                newer
                    .ops
                    .retain(|op| !op.nodes().iter().any(|n| old.contains(n)));
            }
            newer.ops.append(&mut step.ops);
            step.ops = newer.ops;
        }
        self.undo.push(step);
        result
    }

    /// Undoes the last transaction and returns who made it.
    pub fn undo(&mut self) -> Result<Option<Origin>, CommitError> {
        let Some(step) = self.undo.pop() else {
            return Ok(None);
        };
        let ops = self.run(step.ops)?;
        self.redo.push(Step {
            ops,
            origin: step.origin.clone(),
        });
        Ok(Some(step.origin))
    }

    pub fn redo(&mut self) -> Result<Option<Origin>, CommitError> {
        let Some(step) = self.redo.pop() else {
            return Ok(None);
        };
        let ops = self.run(step.ops)?;
        self.undo.push(Step {
            ops,
            origin: step.origin.clone(),
        });
        Ok(Some(step.origin))
    }

    /// Stores a change set for review after checking that it applies cleanly now.
    pub fn propose(&mut self, description: String, tx: Transaction) -> Result<u64, CommitError> {
        self.check_base(&tx)?;
        apply_all(&mut (*self.current).clone(), tx.ops.clone())?;
        let id = self.change_sets.len() as u64 + 1;
        self.change_sets.insert(
            id,
            ChangeSet {
                description,
                transaction: tx,
                status: ChangeStatus::Pending,
            },
        );
        Ok(id)
    }

    pub fn change_sets(&self) -> &BTreeMap<u64, ChangeSet> {
        &self.change_sets
    }

    /// The document as it would be after accepting a change set.
    pub fn preview(&self, id: u64) -> Result<Document, CommitError> {
        let change = self
            .change_sets
            .get(&id)
            .ok_or(CommitError::NoSuchChangeSet(id))?;
        self.check_base(&change.transaction)?;
        let mut document = (*self.current).clone();
        apply_all(&mut document, change.transaction.ops.clone())?;
        Ok(document)
    }

    /// Commits a pending change set. It stays pending when it conflicts.
    pub fn accept(&mut self, id: u64) -> Result<u64, CommitError> {
        let tx = self.pending(id)?.transaction.clone();
        let version = self.commit(tx)?;
        self.pending(id)?.status = ChangeStatus::Accepted;
        Ok(version)
    }

    pub fn reject(&mut self, id: u64) -> Result<(), CommitError> {
        self.pending(id)?.status = ChangeStatus::Rejected;
        Ok(())
    }

    fn pending(&mut self, id: u64) -> Result<&mut ChangeSet, CommitError> {
        self.change_sets
            .get_mut(&id)
            .filter(|c| c.status == ChangeStatus::Pending)
            .ok_or(CommitError::NoSuchChangeSet(id))
    }

    // shortcut: any edit to the same paragraph conflicts, shift offsets when live typing and AI edits overlap in the GUI
    fn check_base(&self, tx: &Transaction) -> Result<(), CommitError> {
        let version = self.current.version;
        if tx.base_version > version {
            return Err(CommitError::FutureVersion {
                base: tx.base_version,
                version,
            });
        }
        let mut nodes: Vec<NodeId> = tx
            .ops
            .iter()
            .flat_map(Op::nodes)
            .filter(|n| self.touched.get(n).is_some_and(|v| *v > tx.base_version))
            .collect();
        nodes.sort();
        nodes.dedup();
        if nodes.is_empty() {
            Ok(())
        } else {
            Err(CommitError::Conflict { version, nodes })
        }
    }

    /// Applies ops as one new version and returns the inverse ops.
    fn run(&mut self, ops: Vec<Op>) -> Result<Vec<Op>, EditError> {
        let line = self.journal.as_ref().map(|_| Journal::line(&ops));
        let mut next = (*self.current).clone();
        let inverse = apply_all(&mut next, ops)?;
        if let (Some(journal), Some(line)) = (&mut self.journal, line) {
            journal.append(line);
        }
        next.version += 1;
        for node in inverse.iter().flat_map(Op::nodes) {
            self.touched.insert(node, next.version);
        }
        self.current = Arc::new(next);
        Ok(inverse)
    }
}

fn apply_all(document: &mut Document, ops: Vec<Op>) -> Result<Vec<Op>, EditError> {
    let mut inverse = ops
        .into_iter()
        .map(|op| document.apply(op))
        .collect::<Result<Vec<_>, _>>()?;
    inverse.reverse();
    Ok(inverse)
}

#[cfg(test)]
mod tests {
    use super::*;
    use model::{Block, CharFormat, Inline, Paragraph};
    use proptest::prelude::*;

    fn store(texts: &[&str]) -> Store {
        let blocks = texts
            .iter()
            .enumerate()
            .map(|(i, text)| {
                Arc::new(Block::Paragraph(Paragraph {
                    id: NodeId(i as u64),
                    style: None,
                    inlines: vec![Inline::Text {
                        text: (*text).into(),
                        format: Default::default(),
                    }],
                    source: 0..0,
                    parent: 0,
                    ends_section: false,
                    format: Default::default(),
                }))
            })
            .collect();
        Store::new(Document {
            version: 0,
            blocks,
            styles: Arc::default(),
        })
    }

    fn edit(
        node: u64,
        range: std::ops::Range<usize>,
        text: &str,
        base_version: u64,
    ) -> Transaction {
        Transaction {
            ops: vec![Op::ReplaceText {
                node: NodeId(node),
                range,
                text: text.into(),
            }],
            origin: Origin::User,
            base_version,
        }
    }

    #[test]
    fn stale_edit_conflicts_only_on_the_same_paragraph() {
        let mut s = store(&["one", "two"]);
        s.commit(edit(0, 0..3, "ONE", 0)).unwrap();
        s.commit(edit(1, 0..3, "TWO", 0)).unwrap();
        assert_eq!(
            s.commit(edit(0, 0..1, "x", 0)),
            Err(CommitError::Conflict {
                version: 2,
                nodes: vec![NodeId(0)]
            })
        );
    }

    #[test]
    fn extended_step_undoes_at_once() {
        let mut s = store(&["", "b"]);
        s.commit(edit(1, 0..1, "c", 0)).unwrap();
        s.commit(edit(0, 0..0, "x", 1)).unwrap();
        s.extend(edit(0, 1..1, "y", 2)).unwrap();
        assert!(s.extend(edit(0, 9..9, "z", 3)).is_err());
        s.undo().unwrap();
        let texts = |s: &Store| {
            s.snapshot()
                .paragraphs()
                .iter()
                .map(|p| p.text())
                .collect::<Vec<_>>()
        };
        assert_eq!(texts(&s), ["", "c"]);
        s.redo().unwrap();
        assert_eq!(texts(&s), ["xy", "c"]);
    }

    #[test]
    fn failed_transaction_changes_nothing() {
        let mut s = store(&["one"]);
        let mut tx = edit(0, 0..1, "x", 0);
        tx.ops.extend(edit(0, 0..99, "", 0).ops);
        let before = s.snapshot();
        assert!(s.commit(tx).is_err());
        assert_eq!(s.snapshot(), before);
    }

    #[test]
    fn change_set_applies_only_when_accepted() {
        let mut s = store(&["one"]);
        let id = s.propose("rename".into(), edit(0, 0..3, "two", 0)).unwrap();
        assert_eq!(s.snapshot().paragraphs()[0].text(), "one");
        s.accept(id).unwrap();
        assert_eq!(s.snapshot().paragraphs()[0].text(), "two");
        assert_eq!(s.accept(id), Err(CommitError::NoSuchChangeSet(id)));
        s.undo().unwrap();
        assert_eq!(s.snapshot().paragraphs()[0].text(), "one");
    }

    #[test]
    fn conflicting_change_set_stays_pending() {
        let mut s = store(&["one"]);
        let id = s.propose("rename".into(), edit(0, 0..3, "two", 0)).unwrap();
        s.commit(edit(0, 0..0, "!", 0)).unwrap();
        assert!(matches!(s.accept(id), Err(CommitError::Conflict { .. })));
        assert_eq!(s.change_sets()[&id].status, ChangeStatus::Pending);
    }

    /// Opens the same file again, as after a crash when the store before was forgotten.
    fn reopen(dir: &std::path::Path) -> (Store, bool) {
        let (journal, ops) = Journal::open(dir, "a.docx".as_ref(), b"content").unwrap();
        let mut s = store(&["hello", "안녕하세요"]);
        let changed = s.recover(journal, ops).unwrap();
        (s, changed)
    }

    /// Lets go of the lock like a crash, without the cleanup of a normal end.
    fn crash(mut s: Store) {
        if let Some(journal) = &mut s.journal {
            journal.append(Journal::line::<Op>(&[]));
        }
    }

    #[test]
    fn only_unsaved_changes_are_recovered() {
        let dir = tempfile::tempdir().unwrap();
        let files = || std::fs::read_dir(dir.path()).unwrap().count();
        let first = |s: &Store| s.snapshot().paragraphs()[0].text();

        let (mut s, changed) = reopen(dir.path());
        assert!(!changed);
        s.commit(edit(0, 0..5, "one", 0)).unwrap();
        // A second window on the same file keeps its own journal.
        let (other, changed) = reopen(dir.path());
        assert!(!changed);
        assert_eq!(files(), 2);
        drop(other);
        assert_eq!(files(), 1);

        s.mark_saved();
        s.commit(edit(0, 3..3, "!", 1)).unwrap();
        drop(s);
        // The saved copy is another file, so both changes are needed. A torn line is left out.
        let path = std::fs::read_dir(dir.path()).unwrap().next().unwrap();
        let path = path.unwrap().path();
        let mut torn = std::fs::read(&path).unwrap();
        torn.extend(b"{\"Ops\":[");
        std::fs::write(&path, torn).unwrap();
        let (mut s, changed) = reopen(dir.path());
        assert!(changed);
        assert_eq!(first(&s), "one!");
        s.undo().unwrap();
        assert_eq!(first(&s), "hello");
        s.redo().unwrap();
        drop(s);

        let (mut s, _) = reopen(dir.path());
        assert_eq!(first(&s), "one!");
        s.mark_saved();
        drop(s);
        assert_eq!(files(), 0);

        let (mut s, changed) = reopen(dir.path());
        assert!(!changed);
        s.commit(edit(0, 0..5, "x", 0)).unwrap();
        s.discard_journal();
        drop(s);
        assert_eq!(files(), 0);
    }

    type Edit = (usize, usize, usize, String, bool, i32);

    fn edits() -> impl Strategy<Value = Vec<Edit>> {
        let text = "[a가\u{301}\u{1F1F0}]{0,3}";
        let edit = (0usize..9, 0usize..12, 0usize..4, text, any::<bool>(), 0..5);
        prop::collection::vec(edit, 1..30)
    }

    fn run_edits(s: &mut Store, edits: Vec<Edit>) {
        for (i, start, len, text, extend, kind) in edits {
            let now = s.snapshot();
            let ids: Vec<NodeId> = now.paragraphs().iter().map(|p| p.id).collect();
            let node = ids[i % ids.len()];
            let mut tx = edit(node.0, start..start + len, &text, now.version);
            match kind {
                0 => tx.ops.push(Op::SplitParagraph {
                    node,
                    at: start,
                    new_node: s.new_id(),
                }),
                1 => {
                    let next = ids[(i + 1) % ids.len()];
                    tx.ops = vec![Op::MergeParagraphs { node, next }];
                }
                2 => {
                    let changes = CharFormat {
                        bold: Some(extend),
                        ..CharFormat::default()
                    };
                    let range = start..start + len;
                    tx.ops = vec![Op::Format {
                        node,
                        range,
                        changes,
                    }];
                }
                _ => {}
            }
            // Out-of-range edits are rejected and must leave no trace.
            let _ = if extend { s.extend(tx) } else { s.commit(tx) };
        }
    }

    proptest! {
        #[test]
        fn a_crash_loses_nothing(before in edits(), undone in 0..6, after in edits()) {
            let dir = tempfile::tempdir().unwrap();
            let (mut s, _) = reopen(dir.path());
            run_edits(&mut s, before);
            for _ in 0..undone {
                s.undo().unwrap();
            }
            let expected = s.snapshot().blocks.clone();
            crash(s);
            let (mut s, _) = reopen(dir.path());
            prop_assert_eq!(&s.snapshot().blocks, &expected);
            // Changes after a recovery go on in the same journal.
            run_edits(&mut s, after);
            let expected = s.snapshot().blocks.clone();
            crash(s);
            let (s, _) = reopen(dir.path());
            prop_assert_eq!(&s.snapshot().blocks, &expected);
        }

        #[test]
        fn undo_all_then_redo_all(edits in edits()) {
            let mut s = store(&["hello", "안녕하세요"]);
            let original = s.snapshot().blocks.clone();
            run_edits(&mut s, edits);
            let edited = s.snapshot().blocks.clone();
            while s.undo().unwrap().is_some() {}
            prop_assert_eq!(&s.snapshot().blocks, &original);
            while s.redo().unwrap().is_some() {}
            prop_assert_eq!(&s.snapshot().blocks, &edited);
        }
    }
}
