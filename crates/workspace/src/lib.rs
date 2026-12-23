//! The desktop app: one window per document, with AI suggestions to review beside it.

mod document_view;
mod grid_view;
#[cfg(unix)]
mod instance;
mod pdf_view;

use std::{
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use codec_pdf::Pdf;
use commands::{OpenDocument, Session};
use document_view::DocumentView;
use engine::Origin;
use futures::{StreamExt, channel::mpsc};
use gpui::{
    Action, App, AppContext, AsyncApp, Bounds, Entity, KeyBinding, KeyBindingContextPredicate,
    Menu, MenuItem, PathPromptOptions, PromptLevel, Render, TitlebarOptions, Window, WindowBounds,
    WindowOptions, actions, px, size,
};
use grid_view::{GridView, WorkbookFile};
use pdf_view::PdfView;

// shortcut: UI text is English only, move it to Fluent messages when the Korean UI is added
actions!(
    docs_binder,
    [
        Open,
        SaveCopy,
        Undo,
        Redo,
        Quit,
        FocusNext,
        FocusPrevious,
        Left,
        Right,
        Up,
        Down,
        LineStart,
        LineEnd,
        SelectLeft,
        SelectRight,
        SelectUp,
        SelectDown,
        SelectLineStart,
        SelectLineEnd,
        SelectAll,
        Backspace,
        Delete,
        Cut,
        CopyText,
        Paste,
        InsertTab,
        LineBreak,
        NewParagraph,
        Bold,
        Italic,
        Underline,
        Strikethrough,
        LargerText,
        SmallerText,
        AlignLeft,
        AlignCenter,
        AlignRight,
        AlignJustify,
        IndentMore,
        IndentLess,
        SingleSpacing,
        OneAndHalfSpacing,
        DoubleSpacing,
        SpaceBefore,
        SpaceAfter,
        Find,
        FindNext,
        FindPrevious,
        CloseFind,
        PageUp,
        PageDown,
        SheetTop,
        SheetBottom,
        EditCell,
        CancelEdit,
        CellBelow,
        CellAbove,
        NextCell,
        PreviousCell,
    ]
);

type SharedSession = Arc<Mutex<Session>>;

fn lock(session: &SharedSession) -> MutexGuard<'_, Session> {
    // Snapshots are swapped whole, so a panic cannot leave a half-edited document behind.
    session.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs the app until the last window closes. Without files it asks for one.
/// When the app already runs, passes the files to it and returns.
pub fn run(files: Vec<PathBuf>) {
    let (requested, mut requests) = mpsc::unbounded::<Vec<PathBuf>>();
    // shortcut: every launch on Windows is its own app, add a named pipe when the app is built there
    #[cfg(unix)]
    if hand_over(&files, requested) {
        return;
    }
    #[cfg(not(unix))]
    drop(requested);
    let session: SharedSession = Arc::new(Mutex::new(Session::new(Origin::User, true)));
    let (changed, mut changes) = mpsc::unbounded::<()>();
    #[cfg(unix)]
    serve_clients(session.clone(), changed);
    #[cfg(not(unix))]
    drop(changed);

    gpui_platform::application().run(move |cx: &mut App| {
        bind_keys(cx);
        document_view::fonts::load(cx);
        cx.set_menus([
            Menu::new("docs-binder").items([MenuItem::action("Quit docs-binder", Quit)]),
            Menu::new("File").items([
                MenuItem::action("Open…", Open),
                MenuItem::action("Save a Copy", SaveCopy),
            ]),
            Menu::new("Edit").items([
                MenuItem::action("Undo", Undo),
                MenuItem::action("Redo", Redo),
                MenuItem::separator(),
                MenuItem::action("Cut", Cut),
                MenuItem::action("Copy", CopyText),
                MenuItem::action("Paste", Paste),
                MenuItem::separator(),
                MenuItem::action("Find…", Find),
                MenuItem::action("Find Next", FindNext),
                MenuItem::action("Find Previous", FindPrevious),
            ]),
            Menu::new("Format").items([
                MenuItem::action("Bold", Bold),
                MenuItem::action("Italic", Italic),
                MenuItem::action("Underline", Underline),
                MenuItem::action("Strikethrough", Strikethrough),
                MenuItem::separator(),
                MenuItem::action("Larger Text", LargerText),
                MenuItem::action("Smaller Text", SmallerText),
                MenuItem::separator(),
                MenuItem::action("Align Left", AlignLeft),
                MenuItem::action("Align Center", AlignCenter),
                MenuItem::action("Align Right", AlignRight),
                MenuItem::action("Justify", AlignJustify),
                MenuItem::separator(),
                MenuItem::action("Increase Indent", IndentMore),
                MenuItem::action("Decrease Indent", IndentLess),
                MenuItem::submenu(Menu::new("Line Spacing").items([
                    MenuItem::action("Single", SingleSpacing),
                    MenuItem::action("1.5 Lines", OneAndHalfSpacing),
                    MenuItem::action("Double", DoubleSpacing),
                ])),
                MenuItem::action("Add or Remove Space Before", SpaceBefore),
                MenuItem::action("Add or Remove Space After", SpaceAfter),
            ]),
        ]);
        cx.on_action({
            let session = session.clone();
            move |_: &Open, cx| choose_files(session.clone(), cx)
        });
        cx.on_action({
            let session = session.clone();
            move |_: &Quit, cx| quit(session.clone(), cx)
        });
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        cx.spawn(async move |cx| {
            while changes.next().await.is_some() {
                cx.update(refresh_all);
            }
        })
        .detach();

        cx.spawn({
            let session = session.clone();
            async move |cx| {
                while let Some(files) = requests.next().await {
                    cx.update(|cx| cx.activate(true));
                    if !files.is_empty() {
                        open_all(files, session.clone(), cx).await;
                    }
                }
            }
        })
        .detach();

        if files.is_empty() {
            choose_files(session, cx);
        } else {
            cx.spawn(async move |cx| open_all(files, session, cx).await)
                .detach();
        }
        cx.activate(true);
    });
}

fn bind_keys(cx: &mut App) {
    let everywhere: Vec<(&str, Box<dyn Action>)> = vec![
        ("secondary-o", Box::new(Open)),
        ("secondary-s", Box::new(SaveCopy)),
        ("secondary-z", Box::new(Undo)),
        ("secondary-shift-z", Box::new(Redo)),
        ("secondary-q", Box::new(Quit)),
        ("secondary-f", Box::new(Find)),
        ("secondary-g", Box::new(FindNext)),
        ("secondary-shift-g", Box::new(FindPrevious)),
        ("tab", Box::new(FocusNext)),
        ("shift-tab", Box::new(FocusPrevious)),
        // Tab types a tab in the document and goes to the next cell, so F6 is the way out of them.
        ("f6", Box::new(FocusNext)),
        ("shift-f6", Box::new(FocusPrevious)),
    ];
    let mut document: Vec<(&str, Box<dyn Action>)> = vec![
        ("left", Box::new(Left)),
        ("right", Box::new(Right)),
        ("up", Box::new(Up)),
        ("down", Box::new(Down)),
        ("home", Box::new(LineStart)),
        ("end", Box::new(LineEnd)),
        ("shift-left", Box::new(SelectLeft)),
        ("shift-right", Box::new(SelectRight)),
        ("shift-up", Box::new(SelectUp)),
        ("shift-down", Box::new(SelectDown)),
        ("shift-home", Box::new(SelectLineStart)),
        ("shift-end", Box::new(SelectLineEnd)),
        ("secondary-a", Box::new(SelectAll)),
        ("backspace", Box::new(Backspace)),
        ("shift-backspace", Box::new(Backspace)),
        ("delete", Box::new(Delete)),
        ("secondary-x", Box::new(Cut)),
        ("secondary-c", Box::new(CopyText)),
        ("secondary-v", Box::new(Paste)),
        ("tab", Box::new(InsertTab)),
        ("shift-enter", Box::new(LineBreak)),
        ("enter", Box::new(NewParagraph)),
        ("secondary-b", Box::new(Bold)),
        ("secondary-i", Box::new(Italic)),
        ("secondary-u", Box::new(Underline)),
        ("secondary-shift-x", Box::new(Strikethrough)),
        // Shift is part of the character, so it is not named here.
        ("secondary->", Box::new(LargerText)),
        ("secondary-<", Box::new(SmallerText)),
        ("secondary-l", Box::new(AlignLeft)),
        ("secondary-e", Box::new(AlignCenter)),
        ("secondary-r", Box::new(AlignRight)),
        ("secondary-j", Box::new(AlignJustify)),
        ("secondary-]", Box::new(IndentMore)),
        ("secondary-[", Box::new(IndentLess)),
    ];
    if cfg!(target_os = "macos") {
        document.extend::<[(&str, Box<dyn Action>); 4]>([
            ("cmd-left", Box::new(LineStart)),
            ("cmd-right", Box::new(LineEnd)),
            ("cmd-shift-left", Box::new(SelectLineStart)),
            ("cmd-shift-right", Box::new(SelectLineEnd)),
        ]);
    }
    let pdf: Vec<(&str, Box<dyn Action>)> = vec![
        ("up", Box::new(Up)),
        ("down", Box::new(Down)),
        ("pageup", Box::new(PageUp)),
        ("pagedown", Box::new(PageDown)),
        ("home", Box::new(LineStart)),
        ("end", Box::new(LineEnd)),
        ("secondary-a", Box::new(SelectAll)),
        ("secondary-c", Box::new(CopyText)),
        ("escape", Box::new(CloseFind)),
    ];
    let grid: Vec<(&str, Box<dyn Action>)> = vec![
        ("left", Box::new(Left)),
        ("right", Box::new(Right)),
        ("up", Box::new(Up)),
        ("down", Box::new(Down)),
        ("shift-left", Box::new(SelectLeft)),
        ("shift-right", Box::new(SelectRight)),
        ("shift-up", Box::new(SelectUp)),
        ("shift-down", Box::new(SelectDown)),
        ("pageup", Box::new(PageUp)),
        ("pagedown", Box::new(PageDown)),
        ("home", Box::new(LineStart)),
        ("end", Box::new(LineEnd)),
        ("secondary-up", Box::new(SheetTop)),
        ("secondary-down", Box::new(SheetBottom)),
        ("secondary-a", Box::new(SelectAll)),
        ("secondary-x", Box::new(Cut)),
        ("secondary-c", Box::new(CopyText)),
        ("secondary-v", Box::new(Paste)),
        ("backspace", Box::new(Backspace)),
        ("shift-backspace", Box::new(Backspace)),
        ("delete", Box::new(Delete)),
        ("f2", Box::new(EditCell)),
        ("escape", Box::new(CancelEdit)),
        ("enter", Box::new(CellBelow)),
        ("shift-enter", Box::new(CellAbove)),
        ("tab", Box::new(NextCell)),
        ("shift-tab", Box::new(PreviousCell)),
    ];
    let find: Vec<(&str, Box<dyn Action>)> = vec![
        ("backspace", Box::new(Backspace)),
        ("enter", Box::new(FindNext)),
        ("shift-enter", Box::new(FindPrevious)),
        ("escape", Box::new(CloseFind)),
    ];
    let mut keys: Vec<_> = everywhere.into_iter().map(|(k, a)| (k, a, None)).collect();
    for (name, bindings) in [
        ("Document", document),
        ("Pdf", pdf),
        ("Grid", grid),
        ("Find", find),
    ] {
        let context: Rc<_> = KeyBindingContextPredicate::parse(name)
            .expect("built-in context")
            .into();
        keys.extend(
            bindings
                .into_iter()
                .map(|(k, a)| (k, a, Some(context.clone()))),
        );
    }
    // Only `load` resolves `secondary` to Cmd or Ctrl.
    let bindings: Vec<_> = keys
        .into_iter()
        .map(|(key, action, context)| {
            KeyBinding::load(key, action, context, false, None, cx).expect("built-in shortcut")
        })
        .collect();
    cx.bind_keys(bindings);
}

/// Whether a running app took the files. Otherwise this app takes those of later launches.
#[cfg(unix)]
fn hand_over(files: &[PathBuf], requested: mpsc::UnboundedSender<Vec<PathBuf>>) -> bool {
    let bound = instance::path().and_then(|path| match mcp_server::socket::bind(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            instance::send(&path, files).map(|()| None)
        }
        bound => bound.map(Some),
    });
    match bound {
        Ok(None) => return true,
        Ok(Some(listener)) => {
            std::thread::spawn(move || {
                let open = |files| requested.unbounded_send(files).is_ok();
                if let Err(e) = instance::serve(&listener, open) {
                    eprintln!("Files opened later get their own app: {e}");
                }
            });
        }
        Err(e) => eprintln!("Cannot share windows with other launches: {e}"),
    }
    false
}

#[cfg(unix)]
fn serve_clients(session: SharedSession, changed: mpsc::UnboundedSender<()>) {
    use mcp_server::socket;

    match socket::path().and_then(|path| socket::bind(&path)) {
        Ok(listener) => {
            std::thread::spawn(move || {
                let on_change = Arc::new(move || {
                    // Fails only while the app is quitting.
                    let _ = changed.unbounded_send(());
                });
                if let Err(e) = socket::serve(listener, session, on_change) {
                    eprintln!("AI clients can no longer connect: {e}");
                }
            });
        }
        Err(e) => eprintln!("AI clients cannot connect to this window: {e}"),
    }
}

fn refresh_all(cx: &mut App) {
    for window in cx.windows() {
        if let Some(window) = window.downcast::<DocumentView>() {
            // Fails only for a window that is closing.
            let _ = window.update(cx, |view, _, cx| view.refresh(cx));
        }
    }
}

fn choose_files(session: SharedSession, cx: &mut App) {
    let chosen = cx.prompt_for_paths(PathPromptOptions {
        files: true,
        directories: false,
        multiple: true,
        prompt: None,
    });
    cx.spawn(async move |cx| {
        let files = match chosen.await {
            Ok(Ok(files)) => files.unwrap_or_default(),
            Ok(Err(e)) => {
                cx.update(|cx| report(format!("Cannot show the file dialog: {e}"), cx));
                Vec::new()
            }
            Err(_) => Vec::new(),
        };
        open_all(files, session, cx).await;
    })
    .detach();
}

enum Opened {
    /// With something to tell the user about it.
    Document(Box<OpenDocument>, Option<String>),
    Pdf(Box<Pdf>),
    Workbook(Box<WorkbookFile>),
}

/// Goes by the content of the file, not by its extension.
fn read_file(path: PathBuf) -> Result<Opened, String> {
    let is_pdf = |path: &Path| -> io::Result<bool> {
        let mut start = Vec::new();
        File::open(path)?.take(1024).read_to_end(&mut start)?;
        Ok(codec_pdf::is_pdf(&start))
    };
    if is_pdf(&path).map_err(|e| e.to_string())? {
        let bytes = fs::read(&path).map_err(|e| e.to_string())?;
        let pdf = Pdf::open(bytes).map_err(|e| e.to_string())?;
        return Ok(Opened::Pdf(Box::new(pdf)));
    }
    let journals = dirs::data_local_dir().map(|data| data.join("docs-binder/journals"));
    let bytes = fs::read(&path).map_err(|e| e.to_string())?;
    if codec_xlsx::is_workbook(bytes.clone()) {
        let file = WorkbookFile::read(path, bytes, journals.as_deref())?;
        return Ok(Opened::Workbook(Box::new(file)));
    }
    drop(bytes);
    let Some(journals) = journals else {
        let document = OpenDocument::read(path).map_err(|e| e.to_string())?;
        let notice = document_view::not_recorded("no user data directory");
        return Ok(Opened::Document(Box::new(document), Some(notice)));
    };
    let (document, recovered) =
        OpenDocument::recover(path, &journals).map_err(|e| e.to_string())?;
    let notice = match recovered {
        Ok(true) => Some("Recovered changes that were not saved. Undo removes them.".into()),
        Ok(false) => None,
        Err(e) => Some(document_view::not_recorded(e)),
    };
    Ok(Opened::Document(Box::new(document), notice))
}

async fn show<V: Render>(
    cx: &mut AsyncApp,
    build: impl FnOnce(&mut Window, &mut App) -> Entity<V> + 'static,
) -> Result<(), String> {
    cx.update(|cx| {
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(1120.), px(820.)),
                cx,
            ))),
            titlebar: Some(TitlebarOptions::default()),
            ..Default::default()
        };
        cx.open_window(options, build)
    })
    .await
    .map(|_| ())
    .map_err(|e| e.to_string())
}

async fn open_all(files: Vec<PathBuf>, session: SharedSession, cx: &mut AsyncApp) {
    for path in files {
        let name = path.display().to_string();
        let title = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let read = cx
            .background_executor()
            .spawn(async move { read_file(path) })
            .await;
        let opened = match read {
            Ok(Opened::Document(document, notice)) => {
                let id = lock(&session).add(*document);
                let session = session.clone();
                show(cx, move |window, cx| {
                    cx.new(|cx| {
                        let mut view = DocumentView::new(session, id, window, cx);
                        if let Some(notice) = notice {
                            view.tell(notice, cx);
                        }
                        view
                    })
                })
                .await
            }
            Ok(Opened::Pdf(pdf)) => {
                show(cx, move |window, cx| {
                    cx.new(|cx| PdfView::new(*pdf, &title, window, cx))
                })
                .await
            }
            Ok(Opened::Workbook(file)) => {
                show(cx, move |window, cx| {
                    cx.new(|cx| GridView::open(*file, window, cx))
                })
                .await
            }
            Err(e) => Err(e),
        };
        if let Err(e) = opened {
            cx.update(|cx| report(format!("Cannot open {name}: {e}"), cx));
        }
    }
    cx.update(|cx| {
        if cx.windows().is_empty() {
            cx.quit();
        }
    });
}

/// Shows an error in the front window, or on stderr when there is none.
fn report(message: String, cx: &mut App) {
    let front = cx.active_window().or_else(|| cx.windows().first().copied());
    let shown = front.is_some_and(|window| {
        window
            .update(cx, |_, window, cx| {
                drop(window.prompt(PromptLevel::Critical, &message, None, &["OK"], cx));
            })
            .is_ok()
    });
    if !shown {
        eprintln!("{message}");
    }
}

fn quit(session: SharedSession, cx: &mut App) {
    // The window that dispatched the action is busy until this returns.
    cx.defer(move |cx| {
        let mut modified = false;
        for window in cx.windows() {
            // Updates fail only for a window that is closing.
            if let Some(window) = window.downcast::<DocumentView>() {
                let _ = window.update(cx, |view, _, cx| view.finish_composition(cx));
            } else if let Some(window) = window.downcast::<GridView>() {
                let _ = window.update(cx, |view, _, cx| {
                    view.finish(cx);
                    modified |= view.is_modified();
                });
            }
        }
        modified |= lock(&session).documents.values().any(|d| d.is_modified());
        let front = cx.active_window().or_else(|| cx.windows().first().copied());
        let leave = move |cx: &mut App| {
            for document in lock(&session).documents.values_mut() {
                document.store.discard_journal();
            }
            for window in cx.windows() {
                if let Some(window) = window.downcast::<GridView>() {
                    // Fails only for a window that is closing.
                    let _ = window.update(cx, |view, _, _| view.discard_journal());
                }
            }
            cx.quit();
        };
        let (true, Some(window)) = (modified, front) else {
            return leave(cx);
        };
        let asked = window.update(cx, |_, window, cx| {
            window.prompt(
                PromptLevel::Warning,
                "Quit without saving?",
                Some("Some documents have changes that are not saved."),
                &["Quit Without Saving", "Cancel"],
                cx,
            )
        });
        if let Ok(answer) = asked {
            cx.spawn(async move |cx| {
                if answer.await == Ok(0) {
                    cx.update(leave);
                }
            })
            .detach();
        }
    });
}
