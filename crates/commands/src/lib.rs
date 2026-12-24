//! Commands shared by every front end. Each one is defined once, with its argument schema.

use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    ops::Range,
    path::{Path, PathBuf},
};

use codec_docx::{Docx, DocxError};
use codec_hwp::HwpError;
use codec_hwpx::{Hwpx, HwpxError};
use engine::{CommitError, Journal, JournalError, Origin, Store, Transaction};
use model::{
    Align, CharFormat, Document, Inline, LineSpacing, NodeId, OBJECT, Op, Paragraph,
    ParagraphFormat,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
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
    Hwpx(#[from] HwpxError),
    #[error(transparent)]
    Hwp(#[from] HwpError),
    #[error(transparent)]
    Commit(#[from] CommitError),
    #[error("no open document {0}")]
    NoSuchDocument(u64),
    #[error("no paragraph {0}")]
    NoSuchParagraph(u64),
    #[error("the text to find must occur exactly once in the paragraph, found {0}")]
    Match(usize),
    #[error("edits must not be empty")]
    NoEdits,
    #[error("the text to find or its replacement starts or ends inside a character")]
    SplitCharacter,
    #[error("an edit needs new_text, a format with at least one value, insert_after or delete")]
    NoChange,
    #[error("delete cannot be combined with other changes to the paragraph")]
    DeleteOnly,
    #[error(
        "the paragraph cannot be removed because no paragraph it can be joined with is next to it; replace its text with an empty text instead"
    )]
    CannotDelete,
    #[error(
        "the text to replace contains an object such as an image; replace the text before or after it"
    )]
    Object,
    #[error("there is no text to format")]
    NothingToFormat,
    #[error("spacing and indents must be 0 to 1584 points, or from -1584 for first_line, not {0}")]
    Length(f64),
    #[error("line_spacing must be 0.05 to 132 lines, not {0}")]
    LineSpacing(f64),
    #[error("color must be six hex digits such as C00000, not {0:?}")]
    Color(String),
    #[error("size must be 1 to 1638 points in steps of 0.5, not {0}")]
    Size(f64),
    #[error("a font name must have 1 to 31 printable characters, not {0:?}")]
    Font(String),
}

enum File {
    Docx(Box<Docx>),
    Hwpx(Box<Hwpx>),
}

impl File {
    /// Goes by the content, not by the name.
    fn open(bytes: Vec<u8>) -> Result<Self, CommandError> {
        if codec_hwp::is_hwp(&bytes) {
            // shortcut: nothing tells the user which objects were left out, show `left_out` when the window has a place for it
            let converted = codec_hwp::to_hwpx(&bytes)?;
            return Ok(Self::Hwpx(Box::new(Hwpx::open(converted.hwpx)?)));
        }
        Ok(match codec_hwpx::is_hwpx(bytes.clone()) {
            true => Self::Hwpx(Box::new(Hwpx::open(bytes)?)),
            false => Self::Docx(Box::new(Docx::open(bytes)?)),
        })
    }

    fn document(&self) -> &Document {
        match self {
            Self::Docx(file) => file.document(),
            Self::Hwpx(file) => file.document(),
        }
    }

    fn save(&self, document: &Document) -> Result<Vec<u8>, CommandError> {
        Ok(match self {
            Self::Docx(file) => file.save(document)?,
            Self::Hwpx(file) => file.save(document)?,
        })
    }

    fn extension(&self) -> &'static str {
        match self {
            Self::Docx(_) => "docx",
            Self::Hwpx(_) => "hwpx",
        }
    }
}

pub struct OpenDocument {
    pub path: PathBuf,
    file: File,
    pub store: Store,
    /// Where this session saved the document before.
    saved_to: Option<PathBuf>,
    saved: std::sync::Arc<model::Document>,
}

impl OpenDocument {
    pub fn read(path: PathBuf) -> Result<Self, CommandError> {
        let bytes = read_bytes(&path)?;
        Self::parse(path, bytes)
    }

    /// Also brings back changes that were not saved before a crash, and keeps new ones in `journals`.
    /// Returns whether there were any. The document opens even when that fails.
    // shortcut: suggestions that wait for review are not kept, add them when clients expect them after a crash
    pub fn recover(
        path: PathBuf,
        journals: &Path,
    ) -> Result<(Self, Result<bool, JournalError>), CommandError> {
        let bytes = read_bytes(&path)?;
        let journal = fs::canonicalize(&path)
            .and_then(|full| Journal::open(journals, &full, &bytes))
            .map_err(JournalError::from);
        let mut document = Self::parse(path, bytes)?;
        let recovered = journal.and_then(|(journal, ops)| document.store.recover(journal, ops));
        Ok((document, recovered))
    }

    fn parse(path: PathBuf, bytes: Vec<u8>) -> Result<Self, CommandError> {
        let file = File::open(bytes)?;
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

fn read_bytes(path: &Path) -> Result<Vec<u8>, CommandError> {
    fs::read(path).map_err(|source| CommandError::File {
        path: path.to_owned(),
        source,
    })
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
        let extension = doc.file.extension();
        let path = write_copy(&doc.path, doc.saved_to.as_deref(), extension, &bytes);
        let path = path.map_err(|source| CommandError::File {
            path: doc.path.clone(),
            source,
        })?;
        doc.saved_to = Some(path.clone());
        doc.saved = doc.store.snapshot();
        doc.store.mark_saved();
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
        command(
            "format_text",
            "Change the character format of text in one paragraph, or the alignment, spacing and indents of the paragraph. Values that are left out stay as they are. Reviewed and saved like replace_text.",
            false,
            format_text,
        ),
        command(
            "insert_paragraphs",
            "Add paragraphs after one paragraph, with its style and alignment. Reviewed and saved like replace_text.",
            false,
            insert_paragraphs,
        ),
        command(
            "delete_paragraph",
            "Remove one paragraph with its text. Reviewed and saved like replace_text.",
            false,
            delete_paragraph,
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
            "Propose several changes to text, format and paragraphs as one change set that the user accepts or rejects as a whole.",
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
            "Open a DOCX, HWPX or HWP file. HWP files are saved as HWPX. Returns the doc_id and version that the other tools need.",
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
    /// Also return the alignment, spacing and indents, and the character format of each piece of text.
    #[serde(default)]
    formats: bool,
}

fn read(session: &mut Session, args: ReadArgs) -> Result<Value, CommandError> {
    let document = session.document(args.doc_id)?.store.snapshot();
    let all = document.paragraphs();
    let paragraphs: Vec<Value> = all
        .iter()
        .skip(args.start)
        .take(args.limit)
        .map(|p| {
            let mut value = json!({ "node": p.id, "style": p.style, "text": p.text() });
            if args.formats {
                let layout = document.styles.layout(p);
                value["align"] = json!(Alignment::from(layout.align.unwrap_or_default()));
                let points = |twips: u32| f64::from(twips) / 20.;
                for (name, length) in [
                    ("space_before", layout.space_before.map(points)),
                    ("space_after", layout.space_after.map(points)),
                    ("indent_left", layout.indent_left.map(points)),
                    ("indent_right", layout.indent_right.map(points)),
                    ("first_line", layout.first_line.map(|v| f64::from(v) / 20.)),
                ] {
                    if let Some(length) = length {
                        value[name] = json!(length);
                    }
                }
                if let Some(spacing) = layout.line_spacing {
                    value["line_spacing"] = match spacing {
                        LineSpacing::Multiple(v) => json!(f64::from(v) / 240.),
                        LineSpacing::AtLeast(v) => json!(format!("at least {} pt", points(v))),
                        LineSpacing::Exactly(v) => json!(format!("exactly {} pt", points(v))),
                    };
                }
                value["formats"] = formats(&document, p);
            }
            value
        })
        .collect();
    Ok(json!({ "version": document.version, "total": all.len(), "paragraphs": paragraphs }))
}

/// The text in pieces of one format each, with only the values that are on or given.
fn formats(document: &Document, p: &Paragraph) -> Value {
    let mut pieces: Vec<(String, CharFormat)> = Vec::new();
    for inline in &p.inlines {
        let Inline::Text { text, format } = inline else {
            continue;
        };
        let format = document.styles.resolve(p, format);
        match pieces.last_mut() {
            Some((before, same)) if *same == format => before.push_str(text),
            _ => pieces.push((text.clone(), format)),
        }
    }
    let pieces = pieces.into_iter().map(|(text, format)| {
        let mut piece = json!({ "text": text });
        for (name, value) in [
            ("bold", format.bold),
            ("italic", format.italic),
            ("underline", format.underline),
            ("strikethrough", format.strike),
        ] {
            if value == Some(true) {
                piece[name] = json!(true);
            }
        }
        if let Some(color) = format.color {
            piece["color"] = json!(format!("{color:06X}"));
        }
        if let Some(half_points) = format.half_points {
            piece["size"] = json!(f64::from(half_points) / 2.);
        }
        for (name, font) in [
            ("font", format.latin_font),
            ("east_asian_font", format.east_asian_font),
        ] {
            if let Some(font) = font {
                piece[name] = json!(&*font);
            }
        }
        piece
    });
    pieces.collect()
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
        new_text: Some(args.new_text),
        ..Edit::default()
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
struct FormatTextArgs {
    doc_id: u64,
    /// Document version the edit is based on.
    base_version: u64,
    /// Paragraph to edit, from read.
    node: u64,
    /// Text to format; must occur exactly once. Omit to format the whole paragraph text.
    text: Option<String>,
    format: Format,
}

fn format_text(session: &mut Session, args: FormatTextArgs) -> Result<Value, CommandError> {
    let edit = Edit {
        node: args.node,
        old_text: args.text,
        format: Some(args.format),
        ..Edit::default()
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
struct InsertArgs {
    doc_id: u64,
    /// Document version the edit is based on.
    base_version: u64,
    /// Paragraph to add after, from read.
    node: u64,
    /// One text for each new paragraph.
    #[schemars(length(min = 1))]
    texts: Vec<String>,
}

fn insert_paragraphs(session: &mut Session, args: InsertArgs) -> Result<Value, CommandError> {
    let edit = Edit {
        node: args.node,
        insert_after: args.texts,
        ..Edit::default()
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
struct DeleteArgs {
    doc_id: u64,
    /// Document version the edit is based on.
    base_version: u64,
    /// Paragraph to remove, from read.
    node: u64,
}

fn delete_paragraph(session: &mut Session, args: DeleteArgs) -> Result<Value, CommandError> {
    let edit = Edit {
        node: args.node,
        delete: true,
        ..Edit::default()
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
struct Format {
    bold: Option<bool>,
    italic: Option<bool>,
    underline: Option<bool>,
    strikethrough: Option<bool>,
    /// Text color as six hex digits, such as C00000.
    color: Option<String>,
    /// Text size in points, in steps of 0.5.
    size: Option<f64>,
    /// Font name for Latin text.
    font: Option<String>,
    /// Font name for Korean, Chinese and Japanese text.
    east_asian_font: Option<String>,
    /// Applies to the whole paragraph, like all values below.
    align: Option<Alignment>,
    /// Space above the paragraph in points.
    space_before: Option<f64>,
    /// Space below the paragraph in points.
    space_after: Option<f64>,
    /// In points.
    indent_left: Option<f64>,
    /// In points.
    indent_right: Option<f64>,
    /// Extra indent of the first line in points. Negative lets it hang out to the left.
    first_line: Option<f64>,
    /// Line spacing in lines, such as 1.5.
    line_spacing: Option<f64>,
}

#[derive(Clone, Copy, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Alignment {
    Left,
    Center,
    Right,
    Justify,
}

impl From<Align> for Alignment {
    fn from(align: Align) -> Self {
        match align {
            Align::Left => Self::Left,
            Align::Center => Self::Center,
            Align::Right => Self::Right,
            Align::Justify => Self::Justify,
        }
    }
}

impl Format {
    fn paragraph(&self) -> Result<ParagraphFormat, CommandError> {
        const MAX: f64 = 1584.;
        let twips = |points: f64| match (0. ..=MAX).contains(&points) {
            true => Ok((points * 20.).round() as u32),
            false => Err(CommandError::Length(points)),
        };
        let first_line = |points: f64| match (-MAX..=MAX).contains(&points) {
            true => Ok((points * 20.).round() as i32),
            false => Err(CommandError::Length(points)),
        };
        let line_spacing = |lines: f64| match (0.05..=132.).contains(&lines) {
            true => Ok(LineSpacing::Multiple((lines * 240.).round() as u32)),
            false => Err(CommandError::LineSpacing(lines)),
        };
        Ok(ParagraphFormat {
            align: self.align.map(|align| match align {
                Alignment::Left => Align::Left,
                Alignment::Center => Align::Center,
                Alignment::Right => Align::Right,
                Alignment::Justify => Align::Justify,
            }),
            space_before: self.space_before.map(twips).transpose()?,
            space_after: self.space_after.map(twips).transpose()?,
            indent_left: self.indent_left.map(twips).transpose()?,
            indent_right: self.indent_right.map(twips).transpose()?,
            first_line: self.first_line.map(first_line).transpose()?,
            line_spacing: self.line_spacing.map(line_spacing).transpose()?,
            ..ParagraphFormat::default()
        })
    }

    fn characters(&self) -> Result<CharFormat, CommandError> {
        let color = |hex: &String| {
            let is_hex = hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit());
            let color = u32::from_str_radix(hex, 16).ok().filter(|_| is_hex);
            color.ok_or_else(|| CommandError::Color(hex.clone()))
        };
        let half_points = |size: f64| {
            let half_points = size * 2.;
            if half_points.fract() == 0. && (2. ..=3276.).contains(&half_points) {
                Ok(half_points as u32)
            } else {
                Err(CommandError::Size(size))
            }
        };
        let font = |name: &String| {
            let is_printable = |c: char| !c.is_control() && !matches!(c, '\u{FFFE}' | '\u{FFFF}');
            // Word cuts longer names off.
            let fits = (1..=31).contains(&name.encode_utf16().count());
            if fits && !name.trim().is_empty() && name.chars().all(is_printable) {
                Ok(name.as_str().into())
            } else {
                Err(CommandError::Font(name.clone()))
            }
        };
        Ok(CharFormat {
            bold: self.bold,
            italic: self.italic,
            underline: self.underline,
            strike: self.strikethrough,
            color: self.color.as_ref().map(color).transpose()?,
            half_points: self.size.map(half_points).transpose()?,
            latin_font: self.font.as_ref().map(font).transpose()?,
            east_asian_font: self.east_asian_font.as_ref().map(font).transpose()?,
            ..CharFormat::default()
        })
    }
}

#[derive(Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Edit {
    /// Paragraph to edit, from read.
    node: u64,
    /// Text to change; must occur exactly once. Omit to change the whole paragraph text.
    old_text: Option<String>,
    /// Replaces the text. Omit to change only the format.
    new_text: Option<String>,
    /// Format of the text, or of new_text when it is given.
    format: Option<Format>,
    /// Texts of new paragraphs to add after this one, with its style and alignment.
    #[serde(default)]
    insert_after: Vec<String>,
    /// Removes the paragraph. Cannot be combined with other changes to it.
    #[serde(default)]
    delete: bool,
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
        ops.extend(changes(&mut scratch, edit, &mut || store.new_id())?);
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

/// The ops of one edit, already applied to `document`.
fn changes(
    document: &mut Document,
    edit: Edit,
    new_id: &mut dyn FnMut() -> NodeId,
) -> Result<Vec<Op>, CommandError> {
    if edit.delete {
        return removal(document, edit);
    }
    let node = NodeId(edit.node);
    let text = |document: &Document| {
        let paragraph = document.paragraph(node);
        paragraph
            .map(Paragraph::text)
            .ok_or(CommandError::NoSuchParagraph(edit.node))
    };
    let mut ops = Vec::new();
    let mut add = |document: &mut Document, op: Op| {
        document.apply(op.clone()).map_err(CommitError::from)?;
        ops.push(op);
        Ok::<_, CommandError>(())
    };
    let before = text(document)?;
    let mut bytes = find(&before, edit.old_text.as_deref())?;
    if let Some(new) = edit.new_text {
        // A client sees only a placeholder, so it must not delete what it stands for.
        if before[bytes.clone()].contains(OBJECT) {
            return Err(CommandError::Object);
        }
        let range = characters(&before, &bytes)?;
        bytes.end = bytes.start + new.len();
        let text = new;
        add(document, Op::ReplaceText { node, range, text })?;
    }
    if let Some(format) = edit.format {
        let changes = format.characters()?;
        if changes != CharFormat::default() {
            let range = characters(&text(document)?, &bytes)?;
            if range.is_empty() {
                return Err(CommandError::NothingToFormat);
            }
            let op = Op::Format {
                node,
                range,
                changes,
            };
            add(document, op)?;
        }
        let changes = format.paragraph()?;
        if changes != ParagraphFormat::default() {
            let set = document.paragraph(node).map(|p| p.format.clone());
            let format = set.unwrap_or_default().with(changes);
            add(document, Op::FormatParagraph { node, format })?;
        }
    }
    let mut last = node;
    for new in edit.insert_after {
        let new_node = new_id();
        let end = document.paragraph(last).map(Paragraph::text);
        let at = end.map_or(0, |t| t.graphemes(true).count());
        let split = Op::SplitParagraph {
            node: last,
            at,
            new_node,
        };
        add(document, split)?;
        if !new.is_empty() {
            let insert = Op::ReplaceText {
                node: new_node,
                range: 0..0,
                text: new,
            };
            add(document, insert)?;
        }
        last = new_node;
    }
    if ops.is_empty() {
        return Err(CommandError::NoChange);
    }
    Ok(ops)
}

/// The ops that remove a paragraph, already applied to `document`: it is emptied and joined with
/// a neighbour, which keeps bookmarks and refuses to cross section breaks and form controls.
fn removal(document: &mut Document, edit: Edit) -> Result<Vec<Op>, CommandError> {
    let other = edit.old_text.is_some() || edit.new_text.is_some() || edit.format.is_some();
    if other || !edit.insert_after.is_empty() {
        return Err(CommandError::DeleteOnly);
    }
    let node = NodeId(edit.node);
    let all = document.paragraphs();
    let at = all.iter().position(|p| p.id == node);
    let at = at.ok_or(CommandError::NoSuchParagraph(edit.node))?;
    let text = all[at].text();
    if text.contains(OBJECT) {
        return Err(CommandError::Object);
    }
    let next = all.get(at + 1).map(|p| (node, p.id));
    let before = at.checked_sub(1).map(|i| (all[i].id, node));
    let mut ops = Vec::new();
    if !text.is_empty() {
        ops.push(Op::ReplaceText {
            node,
            range: 0..text.graphemes(true).count(),
            text: String::new(),
        });
    }
    for op in &ops {
        document.apply(op.clone()).map_err(CommitError::from)?;
    }
    for (node, next) in [next, before].into_iter().flatten() {
        let op = Op::MergeParagraphs { node, next };
        if document.apply(op.clone()).is_ok() {
            ops.push(op);
            return Ok(ops);
        }
    }
    Err(CommandError::CannotDelete)
}

/// Byte range of the only occurrence of `part`, or of the whole text without one.
fn find(text: &str, part: Option<&str>) -> Result<Range<usize>, CommandError> {
    let Some(part) = part else {
        return Ok(0..text.len());
    };
    let count = if part.is_empty() {
        0
    } else {
        text.matches(part).count()
    };
    match text.find(part) {
        Some(start) if count == 1 => Ok(start..start + part.len()),
        _ => Err(CommandError::Match(count)),
    }
}

/// The byte range counted in grapheme clusters, as ops need it.
fn characters(text: &str, bytes: &Range<usize>) -> Result<Range<usize>, CommandError> {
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
    Ok(index(bytes.start)?..index(bytes.end)?)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SaveArgs {
    doc_id: u64,
}

fn save(session: &mut Session, args: SaveArgs) -> Result<Value, CommandError> {
    Ok(json!({ "path": session.save(args.doc_id)? }))
}

/// Atomically writes `name.edited.` with `extension` beside the original. Replaces only `own`, the
/// copy written before.
pub fn write_copy(
    original: &Path,
    own: Option<&Path>,
    extension: &str,
    bytes: &[u8],
) -> io::Result<PathBuf> {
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
        let path = dir.join(format!("{stem}.edited{suffix}.{extension}"));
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
        docx("<w:r><w:t>가나 가나 e\u{301}</w:t></w:r>")
    }

    /// A document of one paragraph.
    fn docx(runs: &str) -> Vec<u8> {
        let document = format!("<w:document><w:body><w:p>{runs}</w:p></w:body></w:document>");
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, content) in [
            (
                "_rels/.rels",
                r#"<Relationships><Relationship Type="x/officeDocument" Target="word/document.xml"/></Relationships>"#,
            ),
            ("word/document.xml", document.as_str()),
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
    fn formats_are_checked_and_saved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.docx");
        fs::write(&path, sample()).unwrap();
        let mut s = Session::new(Origin::Cli, false);
        call(&mut s, "open", json!({ "path": path })).unwrap();
        let format = |s: &mut Session, text: Option<&str>, format: Value| {
            let args = json!({ "doc_id": 1, "base_version": 0, "node": 1, "text": text, "format": format });
            call(s, "format_text", args)
        };
        for color in ["+C0000", "C0000", "빨강"] {
            let result = format(&mut s, None, json!({ "color": color }));
            assert!(matches!(result, Err(CommandError::Color(_))));
        }
        for size in [0.5, 10.3, 1638.5, -4.] {
            let result = format(&mut s, None, json!({ "size": size }));
            assert!(matches!(result, Err(CommandError::Size(_))));
        }
        for font in ["", " ", "a\nb", &"a".repeat(32)] {
            for name in ["font", "east_asian_font"] {
                let result = format(&mut s, None, json!({ name: font }));
                assert!(matches!(result, Err(CommandError::Font(_))));
            }
        }
        for (name, value) in [
            ("indent_left", -1.),
            ("space_after", 1585.),
            ("first_line", -1585.),
        ] {
            let result = format(&mut s, None, json!({ name: value }));
            assert!(matches!(result, Err(CommandError::Length(_))));
        }
        let result = format(&mut s, None, json!({ "line_spacing": 0 }));
        assert!(matches!(result, Err(CommandError::LineSpacing(_))));
        let nothing = format(&mut s, None, json!({}));
        assert!(matches!(nothing, Err(CommandError::NoChange)));

        let all = json!({ "bold": true, "color": "c00000", "size": 10.5, "font": "Arial", "east_asian_font": "맑은 고딕", "align": "center", "indent_left": 36, "first_line": -18, "space_after": 6, "line_spacing": 1.5 });
        format(&mut s, Some("나 가"), all).unwrap();
        let saved = call(&mut s, "save", json!({ "doc_id": 1 })).unwrap();
        call(&mut s, "open", json!({ "path": saved["path"] })).unwrap();
        let read = call(&mut s, "read", json!({ "doc_id": 2, "formats": true })).unwrap();
        let p = &read["paragraphs"][0];
        assert_eq!(p["align"], "center");
        let layout = ["indent_left", "first_line", "space_after", "line_spacing"].map(|n| &p[n]);
        assert_eq!(layout, [36., -18., 6., 1.5].map(|v| json!(v)).each_ref());
        assert!(p.get("space_before").is_none());
        let pieces = p["formats"].as_array().unwrap();
        let changed = json!({ "text": "나 가", "bold": true, "color": "C00000", "size": 10.5, "font": "Arial", "east_asian_font": "맑은 고딕" });
        assert_eq!(pieces.iter().filter(|p| p["bold"] == true).count(), 1);
        assert!(pieces.contains(&changed));
        let text: String = pieces.iter().filter_map(|p| p["text"].as_str()).collect();
        assert_eq!(p["text"], text);
    }

    #[test]
    fn clients_cannot_delete_objects() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.docx");
        fs::write(&path, docx("<w:r><w:t>ab</w:t><w:drawing/></w:r>")).unwrap();
        let mut s = Session::new(Origin::Cli, false);
        call(&mut s, "open", json!({ "path": path })).unwrap();
        let mut edit = |old: Option<&str>| {
            let args = json!({ "doc_id": 1, "base_version": 0, "node": 1, "old_text": old, "new_text": "x" });
            call(&mut s, "replace_text", args)
        };
        assert!(matches!(edit(None), Err(CommandError::Object)));
        assert!(matches!(edit(Some("b\u{FFFC}")), Err(CommandError::Object)));
        edit(Some("ab")).unwrap();
        let text = s.document(1).unwrap().store.snapshot().paragraphs()[0].text();
        assert_eq!(text, "x\u{FFFC}");
    }

    #[test]
    fn paragraphs_are_added_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.docx");
        let next = "</w:p><w:p><w:r><w:t>b</w:t></w:r></w:p><w:tbl><w:tr><w:tc><w:p/></w:tc></w:tr></w:tbl><w:p>";
        let body = format!(
            r#"<w:pPr><w:pStyle w:val="S"/></w:pPr><w:r><w:t>a</w:t></w:r>{next}<w:r><w:t>c</w:t><w:drawing/></w:r>"#
        );
        fs::write(&path, docx(&body)).unwrap();
        let mut s = Session::new(Origin::Cli, false);
        call(&mut s, "open", json!({ "path": path })).unwrap();
        let nodes = |s: &mut Session, id: u64| -> Vec<(u64, String, bool)> {
            let d = s.document(id).unwrap().store.snapshot();
            let all = d.paragraphs();
            all.iter()
                .map(|p| (p.id.0, p.text(), p.style.is_some()))
                .collect()
        };
        let before = nodes(&mut s, 1);
        let run = |s: &mut Session, name: &str, version: u64, node: u64, texts: Option<Value>| {
            let mut args = json!({ "doc_id": 1, "base_version": version, "node": node });
            if let Some(texts) = texts {
                args["texts"] = texts;
            }
            call(s, name, args)
        };
        let texts = Some(json!(["x", "", "y"]));
        run(&mut s, "insert_paragraphs", 0, before[0].0, texts).unwrap();
        // The first one joins the paragraph after it, "b" has a table after it and joins "y".
        run(&mut s, "delete_paragraph", 1, before[0].0, None).unwrap();
        run(&mut s, "delete_paragraph", 2, before[1].0, None).unwrap();
        for (node, object) in [(before[2].0, false), (before[3].0, true)] {
            let error = run(&mut s, "delete_paragraph", 3, node, None).unwrap_err();
            assert_eq!(matches!(error, CommandError::Object), object);
            assert_eq!(matches!(error, CommandError::CannotDelete), !object);
        }
        let saved = call(&mut s, "save", json!({ "doc_id": 1 })).unwrap();
        call(&mut s, "open", json!({ "path": saved["path"] })).unwrap();
        let left: Vec<_> = nodes(&mut s, 2)
            .into_iter()
            .map(|(_, text, styled)| (text, styled))
            .collect();
        let expected = [
            ("x", true),
            ("", true),
            ("y", true),
            ("", false),
            ("c\u{FFFC}", false),
        ];
        assert_eq!(left, expected.map(|(t, s)| (t.to_owned(), s)));
    }

    #[test]
    fn a_new_text_takes_its_format() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.docx");
        fs::write(&path, sample()).unwrap();
        let mut s = Session::new(Origin::Mcp { client: "c".into() }, true);
        s.add(OpenDocument::read(path).unwrap());
        let propose = |s: &mut Session, edit: Value| {
            let args =
                json!({ "doc_id": 1, "base_version": 0, "description": "d", "edits": [edit] });
            call(s, "propose_changes", args)
        };
        let edit = json!({ "node": 1, "old_text": "나 가", "new_text": "xyz", "format": { "italic": true } });
        propose(&mut s, edit).unwrap();
        let ops = &s.document(1).unwrap().store.change_sets()[&1]
            .transaction
            .ops;
        assert!(matches!(&ops[1], Op::Format { range, .. } if *range == (1..4)));
        let empty = json!({ "node": 1, "new_text": "", "format": { "italic": true } });
        assert!(matches!(
            propose(&mut s, empty),
            Err(CommandError::NothingToFormat)
        ));
    }

    #[test]
    fn unsaved_edits_come_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.docx");
        let journals = dir.path().join("journals");
        fs::write(&path, sample()).unwrap();
        let open = || {
            let (document, recovered) = OpenDocument::recover(path.clone(), &journals).unwrap();
            let mut s = Session::new(Origin::Cli, false);
            s.add(document);
            (s, recovered.unwrap())
        };
        let (mut s, recovered) = open();
        assert!(!recovered);
        let args = json!({ "doc_id": 1, "base_version": 0, "node": 1, "new_text": "다" });
        call(&mut s, "replace_text", args).unwrap();
        drop(s);

        let (mut s, recovered) = open();
        assert!(recovered);
        let document = s.document(1).unwrap();
        assert!(document.is_modified());
        assert_eq!(document.store.snapshot().paragraphs()[0].text(), "다");
        assert_eq!(fs::read(&path).unwrap(), sample());
        s.save(1).unwrap();
        drop(s);
        assert!(!open().1);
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
