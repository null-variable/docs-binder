//! The desktop app: one window per document, with AI suggestions to review beside it.

mod document_view;

use std::{
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use commands::{OpenDocument, Session};
use document_view::DocumentView;
use engine::Origin;
use futures::{StreamExt, channel::mpsc};
use gpui::{
    Action, App, AppContext, AsyncApp, Bounds, KeyBinding, Menu, MenuItem, PathPromptOptions,
    PromptLevel, TitlebarOptions, WindowBounds, WindowOptions, actions, px, size,
};

// shortcut: UI text is English only, move it to Fluent messages when the Korean UI is added
actions!(docs_binder, [Open, SaveCopy, Undo, Redo, Quit]);

type SharedSession = Arc<Mutex<Session>>;

fn lock(session: &SharedSession) -> MutexGuard<'_, Session> {
    // Snapshots are swapped whole, so a panic cannot leave a half-edited document behind.
    session.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs the app until the last window closes. Without files it asks for one.
pub fn run(files: Vec<PathBuf>) {
    let session: SharedSession = Arc::new(Mutex::new(Session::new(Origin::User, true)));
    let (changed, mut changes) = mpsc::unbounded::<()>();
    #[cfg(unix)]
    serve_clients(session.clone(), changed);
    #[cfg(not(unix))]
    drop(changed);

    gpui_platform::application().run(move |cx: &mut App| {
        bind_keys(cx);
        cx.set_menus([
            Menu::new("docs-binder").items([MenuItem::action("Quit docs-binder", Quit)]),
            Menu::new("File").items([
                MenuItem::action("Open…", Open),
                MenuItem::action("Save a Copy", SaveCopy),
            ]),
            Menu::new("Edit").items([
                MenuItem::action("Undo", Undo),
                MenuItem::action("Redo", Redo),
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
    let keys: [(&str, Box<dyn Action>); 5] = [
        ("secondary-o", Box::new(Open)),
        ("secondary-s", Box::new(SaveCopy)),
        ("secondary-z", Box::new(Undo)),
        ("secondary-shift-z", Box::new(Redo)),
        ("secondary-q", Box::new(Quit)),
    ];
    // Only `load` resolves `secondary` to Cmd or Ctrl.
    let bindings = keys.map(|(key, action)| {
        KeyBinding::load(key, action, None, false, None, cx).expect("built-in shortcut")
    });
    cx.bind_keys(bindings);
}

#[cfg(unix)]
fn serve_clients(session: SharedSession, changed: mpsc::UnboundedSender<()>) {
    use mcp_server::socket;

    // shortcut: a second app instance runs without AI access, hand its files to the first one when files open from the OS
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

async fn open_all(files: Vec<PathBuf>, session: SharedSession, cx: &mut AsyncApp) {
    for path in files {
        let name = path.display().to_string();
        let read = cx
            .background_executor()
            .spawn(async move { OpenDocument::read(path) })
            .await;
        let opened = match read {
            Ok(document) => {
                let id = lock(&session).add(document);
                let session = session.clone();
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
                    cx.open_window(options, move |window, cx| {
                        cx.new(|cx| DocumentView::new(session, id, window, cx))
                    })
                })
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
            }
            Err(e) => Err(e.to_string()),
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
        let modified = lock(&session).documents.values().any(|d| d.is_modified());
        let front = cx.active_window().or_else(|| cx.windows().first().copied());
        let (true, Some(window)) = (modified, front) else {
            return cx.quit();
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
                    cx.update(|cx| cx.quit());
                }
            })
            .detach();
        }
    });
}
