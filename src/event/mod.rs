use std::sync::mpsc;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{backend::Backend, widgets::ListState, Terminal};

use crate::{
    app::{App, InputMode},
    directory_store::DirectoryIndex,
    event::keymap::KeymapRuntime,
    exit::{may_exit, Clipboard},
    file_reader_content::FileContent,
    operations::{CopyMessage, DeleteMessage},
    render::image_renderer::ImageRenderer,
    status_bar::StatusBar,
};

pub mod background;
pub mod file_actions;
pub mod index_manager;
pub mod keymap;
pub mod navigation;
pub mod normal;
pub mod palette;
pub mod popups;
pub mod search;
pub mod sort;
pub mod transfer;

/// The main loop's mutable state, shared by drawing and the key handlers.
pub struct LoopState {
    pub app: App,
    pub state: ListState,
    pub file_reader_content: FileContent<'static>,
    pub image_renderer: ImageRenderer,
    pub status_bar: StatusBar,
    pub index: DirectoryIndex,
    /// Copy progress receiver (for async copy operations)
    pub copy_receiver: Option<mpsc::Receiver<CopyMessage>>,
    /// Delete progress receiver (for async delete operations)
    pub delete_receiver: Option<mpsc::Receiver<DeleteMessage>>,
    /// File chosen with Enter, handled after the terminal is restored
    pub selected_file: Option<String>,
    pub quit_error: Option<String>,
    /// Where the copy actions put text (`exit::system_clipboard` outside tests).
    pub clipboard: Clipboard,
}

/// What the main loop does after a key handler returns.
pub enum LoopControl {
    /// Go on to the next iteration.
    Continue,
    /// Leave the loop, then restore the terminal.
    Break,
    /// Return from `main` at once; the handler already restored the terminal.
    Return,
}

/// The key the main loop acts on, if any. Windows reports each key's release as well
/// as its press (a held key repeats as presses), so only presses count, or every key
/// would act twice.
pub fn pressed_key(event: Event) -> Option<KeyEvent> {
    match event {
        Event::Key(key) if key.kind == KeyEventKind::Press => Some(key),
        _ => None,
    }
}

/// Runs before every mode's handler. Ctrl-C quits like `q`; any other Ctrl or Alt
/// character is swallowed so it never acts as, or types, the plain character, except
/// a Ctrl chord the keymap binds, which goes on to Normal or visual mode (never to a
/// popup).
/// Shift passes through. Returns `None` for keys the current mode should handle.
pub fn handle_modifier_key<B: Backend>(
    key: KeyEvent,
    keymap: &KeymapRuntime,
    loop_state: &mut LoopState,
    terminal: &mut Terminal<B>,
) -> Option<LoopControl> {
    if !matches!(key.code, KeyCode::Char(_))
        || !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        return None;
    }
    let LoopState {
        app,
        status_bar,
        copy_receiver,
        quit_error,
        ..
    } = loop_state;
    if key.code == KeyCode::Char('c')
        && key.modifiers.contains(KeyModifiers::CONTROL)
        && may_exit(
            app,
            status_bar,
            "Ctrl-C",
            copy_receiver,
            terminal,
            quit_error,
        )
    {
        return Some(LoopControl::Break);
    }
    if matches!(app.input_mode, InputMode::Normal | InputMode::Visual)
        && !key.modifiers.contains(KeyModifiers::ALT)
        && keymap.binds(key)
    {
        return None;
    }
    Some(LoopControl::Continue)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key_with_kind(kind: KeyEventKind) -> Event {
        Event::Key(KeyEvent::new_with_kind(
            KeyCode::Char('j'),
            KeyModifiers::NONE,
            kind,
        ))
    }

    #[test]
    fn pressed_key_returns_a_press() {
        let key = pressed_key(key_with_kind(KeyEventKind::Press)).unwrap();
        assert_eq!(key.code, KeyCode::Char('j'));
        assert_eq!(key.kind, KeyEventKind::Press);
    }

    #[test]
    fn pressed_key_drops_release_and_repeat() {
        for kind in [KeyEventKind::Release, KeyEventKind::Repeat] {
            assert_eq!(pressed_key(key_with_kind(kind)), None);
        }
    }

    #[test]
    fn pressed_key_drops_non_key_events() {
        assert_eq!(pressed_key(Event::Resize(80, 24)), None);
    }
}
