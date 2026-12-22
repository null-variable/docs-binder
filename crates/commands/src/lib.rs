//! Commands shared by every front end. Each one is defined once, with its argument schema.

use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use codec_docx::{Docx, DocxError};
use engine::{CommitError, Origin, Store, Transaction};
use model::{Document, NodeId, Op};
use schemars::JsonSchema;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use unicode_segmentation::UnicodeSegmentation;

#[derive(Debug, thiserror::Error)]
pub enum CommandError {
    #[error("invalid arguments: {0}")]
    Arguments(#[from] serde_json::Error),
    #[error("{path}: {source}")]
    File { path: PathBuf, source: io::Error },
    #[error(transparent)]
    Docx(#[from] DocxError),
    #[error(transparent)]
    Commit(#[from] CommitError),
    #[error("no open document {0}")]
    NoSuchDocument(u64),
    #[error("no paragraph {0}")]
    NoSuchParagraph(u64),
    #[error("old_text must occur exactly once in the paragraph, found {0}")]
    Match(usize),
    #[error("edits must not be empty")]
    NoEdits,
    #[error("old_text starts or ends inside a character")]
    SplitCharacter,
}

pub struct OpenDocument {
    pub path: PathBuf,
    file: Docx,
    pub store: Store,
    /// Where this session saved the document before.
    saved_to: Option<PathBuf>,
    saved: std::sync::Arc<model::Document>,
}

impl OpenDocument {
    pub fn read(path: PathBuf) -> Result<Self, CommandError> {
        let bytes = fs::read(&path).map_err(|source| CommandError::File {
            path: path.clone(),
            source,
        })?;
        let file = Docx::open(bytes)?;
        let store = Store::new(file.document().clone());
        let saved = store.snapshot();
        Ok(Self {
            path,
            file,
            store,
            saved_to: None,
            saved,
        })
    }

    pub fn is_modified(&self) -> bool {
        // Undo makes a new version, so only the content tells whether something is unsaved.
        self.store.snapshot().blocks != self.saved.blocks
    }
}

/// Open documents and who is editing them. Originals are never written.
pub struct Session {
    pub origin: Origin,
    /// Edits become change sets that wait for the user instead of being committed.
    pub review: bool,
    pub documents: BTreeMap<u64, OpenDocument>,
    /// Ids are not reused, so a client cannot reach another document through an old id.
    last_id: u64,
}

impl Session {
    pub fn new(origin: Origin, review: bool) -> Self {
        Self {
            origin,
            review,
            documents: BTreeMap::new(),
            last_id: 0,
        }
    }

    pub fn add(&mut self, document: OpenDocument) -> u64 {
        self.last_id += 1;
        self.documents.insert(self.last_id, document);
        self.last_id
    }

    /// Saves to a new file next to the original and returns its path.
    pub fn save(&mut self, id: u64) -> Result<PathBuf, CommandError> {
        let doc = self.document(id)?;
        let bytes = doc.file.save(&doc.store.snapshot())?;
        let path = write_copy(&doc.path, doc.saved_to.as_deref(), &bytes).map_err(|source| {
            CommandError::File {
                path: doc.path.clone(),
                source,
            }
        })?;
        doc.saved_to = Some(path.clone());
        doc.saved = doc.store.snapshot();
        Ok(path)
    }

    pub fn document(&mut self, id: u64) -> Result<&mut OpenDocument, CommandError> {
        self.documents
            .get_mut(&id)
            .ok_or(CommandError::NoSuchDocument(id))
    }
}

type Run = Box<dyn Fn(&mut Session, Value) -> Result<Value, CommandError> + Send + Sync>;

pub struct Command {
    pub name: &'static str,
    pub description: &'static str,
    pub read_only: bool,
    /// JSON Schema of the arguments.
    pub schema: Value,
    pub run: Run,
}

fn command<A: DeserializeOwned + JsonSchema + 'static>(
    name: &'static str,
    description: &'static str,
    read_only: bool,
    run: fn(&mut Session, A) -> Result<Value, CommandError>,
) -> Command {
    Command {
        name,
        description,
        read_only,
        schema: schemars::schema_for!(A).into(),
        run: Box::new(move |session, args| run(session, serde_json::from_value(args)?)),
    }
}

/// Commands for a session with a review panel, or for one that works alone.
pub fn commands(review: bool) -> Vec<Command> {
    let mut all = vec![
        command(
            "read",
            "Read paragraphs in order, including those in table cells. Read a section at a time with start and limit. U+FFFC in text marks an object such as an image.",
            true,
            read,
        ),
        command(
            "replace_text",
            "Replace text in one paragraph. In the app this proposes a change that the user reviews; without the app it edits the open document, and nothing is written to disk until save. If the paragraph changed since base_version, read it again and retry.",
            false,
            replace_text,
        ),
    ];
    all.extend(if review {
        review_commands()
    } else {
        file_commands()
    });
    all
}

fn review_commands() -> Vec<Command> {
    vec![
        command(
            "list_documents",
            "List the documents open in the app with their doc_id and version.",
            true,
            list_documents,
        ),
        command(
            "propose_changes",
            "Propose several text replacements as one change set that the user accepts or rejects as a whole.",
            false,
            propose_changes,
        ),
        command(
            "get_change_status",
            "Tell whether a proposed change set is pending, accepted or rejected.",
            true,
            get_change_status,
        ),
    ]
}

fn file_commands() -> Vec<Command> {
    vec![
        command(
            "open",
            "Open a DOCX file. Returns the doc_id and version that the other tools need.",
            true,
            open,
        ),
        command(
            "save",
            "Save the edited document as a new file next to the original, which stays unchanged. Returns the new path.",
            false,
            save,
        ),
    ]
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct OpenArgs {
    /// Path of the file.
    path: PathBuf,
}

fn open(session: &mut Session, args: OpenArgs) -> Result<Value, CommandError> {
    let id = session.add(OpenDocument::read(args.path)?);
    let paragraphs = session.document(id)?.store.snapshot().paragraphs().len();
    Ok(json!({ "doc_id": id, "version": 0, "paragraphs": paragraphs }))
}

fn default_limit() -> usize {
    200
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    doc_id: u64,
    /// Index of the first paragraph to return.
    #[serde(default)]
    start: usize,
    /// Maximum number of paragraphs to return.
    #[serde(default = "default_limit")]
    limit: usize,
}

fn read(session: &mut Session, args: ReadArgs) -> Result<Value, CommandError> {
    let document = session.document(args.doc_id)?.store.snapshot();
    let all = document.paragraphs();
    let paragraphs: Vec<Value> = all
        .iter()
        .skip(args.start)
        .take(args.limit)
        .map(|p| json!({ "node": p.id, "style": p.style, "text": p.text() }))
        .collect();
    Ok(json!({ "version": document.version, "total": all.len(), "paragraphs": paragraphs }))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReplaceTextArgs {
    doc_id: u64,
    /// Document version the edit is based on.
    base_version: u64,
    /// Paragraph to edit, from read.
    node: u64,
    /// Text to replace; must occur exactly once. Omit to replace the whole paragraph text.
    old_text: Option<String>,
    new_text: String,
}

fn replace_text(session: &mut Session, args: ReplaceTextArgs) -> Result<Value, CommandError> {
    let edit = Edit {
        node: args.node,
        old_text: args.old_text,
        new_text: args.new_text,
    };
    submit(
        session,
        args.doc_id,
        args.base_version,
        String::new(),
        vec![edit],
    )
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Edit {
    /// Paragraph to edit, from read.
    node: u64,
    /// Text to replace; must occur exactly once. Omit to replace the whole paragraph text.
    old_text: Option<String>,
    new_text: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ProposeArgs {
    doc_id: u64,
    /// Document version the edits are based on.
    base_version: u64,
    /// What the change set does, shown to the user.
    description: String,
    /// Applied in order; each one sees the result of the ones before it.
    #[schemars(length(min = 1))]
    edits: Vec<Edit>,
}

fn propose_changes(session: &mut Session, args: ProposeArgs) -> Result<Value, CommandError> {
    if args.edits.is_empty() {
        return Err(CommandError::NoEdits);
    }
    submit(
        session,
        args.doc_id,
        args.base_version,
        args.description,
        args.edits,
    )
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListArgs {}

fn list_documents(session: &mut Session, _: ListArgs) -> Result<Value, CommandError> {
    let documents: Vec<Value> = session
        .documents
        .iter()
        .map(|(id, d)| json!({ "doc_id": id, "path": d.path, "version": d.store.snapshot().version }))
        .collect();
    Ok(json!({ "documents": documents }))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct StatusArgs {
    doc_id: u64,
    change_set: u64,
}

fn get_change_status(session: &mut Session, args: StatusArgs) -> Result<Value, CommandError> {
    let store = &session.document(args.doc_id)?.store;
    let change = store
        .change_sets()
        .get(&args.change_set)
        .ok_or(CommitError::NoSuchChangeSet(args.change_set))?;
    Ok(json!({ "status": change.status, "version": store.snapshot().version }))
}

/// Proposes the edits when the session is reviewed, commits them otherwise.
fn submit(
    session: &mut Session,
    doc_id: u64,
    base_version: u64,
    description: String,
    edits: Vec<Edit>,
) -> Result<Value, CommandError> {
    let (origin, review) = (session.origin.clone(), session.review);
    let store = &mut session.document(doc_id)?.store;
    let mut scratch = (*store.snapshot()).clone();
    let mut ops = Vec::new();
    for edit in edits {
        let op = replacement(&scratch, edit)?;
        scratch.apply(op.clone()).map_err(CommitError::from)?;
        ops.push(op);
    }
    let tx = Transaction {
        ops,
        origin,
        base_version,
    };
    Ok(if review {
        json!({ "change_set": store.propose(description, tx)?, "status": "pending" })
    } else {
        json!({ "version": store.commit(tx)? })
    })
}

fn replacement(document: &Document, edit: Edit) -> Result<Op, CommandError> {
    let node = NodeId(edit.node);
    let text = document
        .paragraph(node)
        .ok_or(CommandError::NoSuchParagraph(edit.node))?
        .text();
    let bytes = match &edit.old_text {
        None => 0..text.len(),
        Some(old) => {
            let count = if old.is_empty() {
                0
            } else {
                text.matches(old.as_str()).count()
            };
            match text.find(old.as_str()) {
                Some(start) if count == 1 => start..start + old.len(),
                _ => return Err(CommandError::Match(count)),
            }
        }
    };
    let boundaries: Vec<usize> = text
        .grapheme_indices(true)
        .map(|(i, _)| i)
        .chain([text.len()])
        .collect();
    let index = |byte| {
        boundaries
            .binary_search(&byte)
            .map_err(|_| CommandError::SplitCharacter)
    };
    Ok(Op::ReplaceText {
        node,
        range: index(bytes.start)?..index(bytes.end)?,
        text: edit.new_text,
    })
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SaveArgs {
    doc_id: u64,
}

fn save(session: &mut Session, args: SaveArgs) -> Result<Value, CommandError> {
    Ok(json!({ "path": session.save(args.doc_id)? }))
}

/// Atomically writes `name.edited.docx`, replacing a file only if this session created it.
fn write_copy(original: &Path, own: Option<&Path>, bytes: &[u8]) -> io::Result<PathBuf> {
    let dir = match original.parent() {
        Some(dir) if dir != Path::new("") => dir,
        _ => Path::new("."),
    };
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.write_all(bytes)?;
    fs::set_permissions(temp.path(), fs::metadata(original)?.permissions())?;
    temp.as_file().sync_all()?;
    if let Some(own) = own {
        temp.persist(own)?;
        return Ok(own.to_owned());
    }
    let stem = original.file_stem().unwrap_or_default().to_string_lossy();
    let mut n = 1;
    loop {
        let suffix = if n == 1 {
            String::new()
        } else {
            format!("-{n}")
        };
        let path = dir.join(format!("{stem}.edited{suffix}.docx"));
        match temp.persist_noclobber(&path) {
            Ok(_) => return Ok(path),
            Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => temp = e.file,
            Err(e) => return Err(e.error),
        }
        n += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use zip::{ZipWriter, write::SimpleFileOptions};

    fn call(session: &mut Session, name: &str, args: Value) -> Result<Value, CommandError> {
        let all = commands(session.review);
        let command = all.iter().find(|c| c.name == name).unwrap();
        (command.run)(session, args)
    }

    fn sample() -> Vec<u8> {
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, content) in [
            (
                "_rels/.rels",
                r#"<Relationships><Relationship Type="x/officeDocument" Target="word/document.xml"/></Relationships>"#,
            ),
            (
                "word/document.xml",
                "<w:document><w:body><w:p><w:r><w:t>가나 가나 e\u{301}</w:t></w:r></w:p></w:body></w:document>",
            ),
        ] {
            zip.start_file(name, SimpleFileOptions::default()).unwrap();
            zip.write_all(content.as_bytes()).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    #[test]
    fn reviewed_edits_wait_for_the_user() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.docx");
        fs::write(&path, sample()).unwrap();
        let mut s = Session::new(Origin::Mcp { client: "c".into() }, true);
        let id = s.add(OpenDocument::read(path).unwrap());

        let proposed = call(
            &mut s,
            "propose_changes",
            json!({ "doc_id": id, "base_version": 0, "description": "d", "edits": [
                { "node": 1, "old_text": "나 가", "new_text": "-" },
                { "node": 1, "old_text": "가-나", "new_text": "끝" },
            ] }),
        )
        .unwrap();
        assert_eq!(proposed, json!({ "change_set": 1, "status": "pending" }));
        let text =
            |s: &mut Session| s.document(id).unwrap().store.snapshot().paragraphs()[0].text();
        assert_eq!(text(&mut s), "가나 가나 e\u{301}");

        s.document(id).unwrap().store.accept(1).unwrap();
        assert_eq!(text(&mut s), "끝 e\u{301}");
        let status = call(
            &mut s,
            "get_change_status",
            json!({ "doc_id": id, "change_set": 1 }),
        );
        assert_eq!(
            status.unwrap(),
            json!({ "status": "accepted", "version": 1 })
        );
    }

    #[test]
    fn edits_go_to_a_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.docx");
        let taken = dir.path().join("a.edited.docx");
        fs::write(&path, sample()).unwrap();
        fs::write(&taken, "user file").unwrap();

        let mut s = Session::new(Origin::Cli, false);
        call(&mut s, "open", json!({ "path": path })).unwrap();
        let edit = |s: &mut Session, version: u64, old: Option<&str>, new: &str| {
            call(
                s,
                "replace_text",
                json!({ "doc_id": 1, "base_version": version, "node": 1, "old_text": old, "new_text": new }),
            )
        };
        assert!(matches!(
            edit(&mut s, 0, Some("가나"), "x"),
            Err(CommandError::Match(2))
        ));
        assert!(matches!(
            edit(&mut s, 0, Some("e"), "x"),
            Err(CommandError::SplitCharacter)
        ));
        edit(&mut s, 0, Some("나 e\u{301}"), "다").unwrap();
        assert!(matches!(
            edit(&mut s, 0, None, "x"),
            Err(CommandError::Commit(CommitError::Conflict { .. }))
        ));

        let saved = call(&mut s, "save", json!({ "doc_id": 1 })).unwrap();
        let again = call(&mut s, "save", json!({ "doc_id": 1 })).unwrap();
        assert_eq!(saved, again);
        assert_eq!(fs::read(&path).unwrap(), sample());
        assert_eq!(fs::read(&taken).unwrap(), b"user file");

        call(&mut s, "open", json!({ "path": saved["path"] })).unwrap();
        let read = call(&mut s, "read", json!({ "doc_id": 2 })).unwrap();
        assert_eq!(read["paragraphs"][0]["text"], "가나 가다");
    }
}
