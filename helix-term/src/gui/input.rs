use helix_term::frontend::FrontendEvent;
use helix_view::input::{Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEventKind};
use winit::{
    event::{ElementState, KeyEvent as WindowKeyEvent, MouseButton as WindowButton},
    keyboard::{Key, ModifiersState, NamedKey},
};

pub fn modifiers(state: ModifiersState) -> KeyModifiers {
    let mut modifiers = KeyModifiers::empty();
    modifiers.set(KeyModifiers::SHIFT, state.shift_key());
    modifiers.set(KeyModifiers::CONTROL, state.control_key());
    modifiers.set(KeyModifiers::ALT, state.alt_key());
    modifiers.set(KeyModifiers::SUPER, state.super_key());
    modifiers
}

pub fn zoom_key(event: &WindowKeyEvent, modifiers: KeyModifiers) -> Option<i32> {
    if event.state != ElementState::Pressed
        || modifiers - KeyModifiers::SHIFT != KeyModifiers::CONTROL
    {
        return None;
    }

    match &event.logical_key {
        Key::Character(text) if matches!(text.as_str(), "+" | "=") => Some(1),
        Key::Character(text) if text == "-" => Some(-1),
        _ => None,
    }
}

pub fn key(event: WindowKeyEvent, modifiers: KeyModifiers) -> Option<FrontendEvent> {
    if event.state != ElementState::Pressed {
        return None;
    }

    let code = match event.logical_key {
        Key::Character(text) => {
            if (modifiers == (KeyModifiers::CONTROL | KeyModifiers::SHIFT)
                && text.eq_ignore_ascii_case("v"))
                || (cfg!(target_os = "macos") && modifiers == KeyModifiers::SUPER && text == "v")
            {
                return Some(FrontendEvent::PasteClipboard);
            }
            let mut chars = text.chars();
            let first = chars.next()?;
            if chars.next().is_some()
                && !modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER)
            {
                return Some(FrontendEvent::Input(Event::Paste(text.to_string())));
            }
            KeyCode::Char(first)
        }
        Key::Named(key) => named_key(key)?,
        _ => return None,
    };

    Some(FrontendEvent::Input(Event::Key(KeyEvent {
        code,
        modifiers,
    })))
}

fn named_key(key: NamedKey) -> Option<KeyCode> {
    Some(match key {
        NamedKey::Space => KeyCode::Char(' '),
        NamedKey::Backspace => KeyCode::Backspace,
        NamedKey::Enter => KeyCode::Enter,
        NamedKey::ArrowLeft => KeyCode::Left,
        NamedKey::ArrowRight => KeyCode::Right,
        NamedKey::ArrowUp => KeyCode::Up,
        NamedKey::ArrowDown => KeyCode::Down,
        NamedKey::Home => KeyCode::Home,
        NamedKey::End => KeyCode::End,
        NamedKey::PageUp => KeyCode::PageUp,
        NamedKey::PageDown => KeyCode::PageDown,
        NamedKey::Tab => KeyCode::Tab,
        NamedKey::Delete => KeyCode::Delete,
        NamedKey::Insert => KeyCode::Insert,
        NamedKey::Escape => KeyCode::Esc,
        NamedKey::CapsLock => KeyCode::CapsLock,
        NamedKey::NumLock => KeyCode::NumLock,
        NamedKey::ScrollLock => KeyCode::ScrollLock,
        NamedKey::PrintScreen => KeyCode::PrintScreen,
        NamedKey::Pause => KeyCode::Pause,
        NamedKey::ContextMenu => KeyCode::Menu,
        NamedKey::F1 => KeyCode::F(1),
        NamedKey::F2 => KeyCode::F(2),
        NamedKey::F3 => KeyCode::F(3),
        NamedKey::F4 => KeyCode::F(4),
        NamedKey::F5 => KeyCode::F(5),
        NamedKey::F6 => KeyCode::F(6),
        NamedKey::F7 => KeyCode::F(7),
        NamedKey::F8 => KeyCode::F(8),
        NamedKey::F9 => KeyCode::F(9),
        NamedKey::F10 => KeyCode::F(10),
        NamedKey::F11 => KeyCode::F(11),
        NamedKey::F12 => KeyCode::F(12),
        _ => return None,
    })
}

pub fn button(button: WindowButton) -> Option<MouseButton> {
    Some(match button {
        WindowButton::Left => MouseButton::Left,
        WindowButton::Right => MouseButton::Right,
        WindowButton::Middle => MouseButton::Middle,
        _ => return None,
    })
}

pub fn scroll(
    amount: f64,
    positive: MouseEventKind,
    negative: MouseEventKind,
) -> impl Iterator<Item = MouseEventKind> {
    let kind = if amount.is_sign_positive() {
        positive
    } else {
        negative
    };
    // Window systems may report very large deltas for a fling. Limit the amount
    // of scrolling queued in a single event.
    std::iter::repeat_n(kind, amount.abs().min(32.) as usize)
}
