//! Which installed font shows the text when the document names one. The document keeps its name.

use gpui::{App, AppContext, Global, SharedString, font, px};
use model::CharFormat;

/// The font families installed on this computer, sorted.
#[derive(Default)]
pub struct Fonts(pub Vec<SharedString>);

impl Global for Fonts {}

/// Lists the installed fonts in the background, which takes too long for the main thread.
pub fn load(cx: &mut App) {
    let text_system = cx.text_system().clone();
    let names = cx.background_spawn(async move { text_system.all_font_names() });
    cx.spawn(async move |cx| {
        let names = names.await;
        cx.update(|cx| {
            let shown = names.into_iter().filter(|n| !n.starts_with('.'));
            cx.set_global(Fonts(shown.map(SharedString::from).collect()));
            crate::refresh_all(cx);
        });
    })
    .detach();
}

/// What choosing a font changes. One without Korean letters leaves the font of Korean text alone.
pub fn choice(name: &SharedString, cx: &App) -> CharFormat {
    let text_system = cx.text_system();
    let id = text_system.resolve_font(&font(name.clone()));
    let korean = text_system.advance(id, px(16.), '가').is_ok();
    CharFormat {
        latin_font: Some(name.as_ref().into()),
        east_asian_font: korean.then(|| name.as_ref().into()),
        ..CharFormat::default()
    }
}
