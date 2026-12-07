//! Hand-rolled `winit::event::WindowEvent` -> `egui::Event` translation.
//!
//! Translates pointer movement/clicks/scroll plus printable `KeyEvent::text`
//! and basic text-editing keys (for room codes, direct IP addresses, and
//! search inputs) without pulling in `egui-winit`.

use egui::{Modifiers, Pos2, Vec2};
use winit::event::{ElementState, KeyEvent, MouseButton, MouseScrollDelta, WindowEvent};
use winit::keyboard::{Key, NamedKey};

/// Translates `winit` window events into `egui::Event`s, tracking pointer
/// position and modifier state across events.
#[derive(Debug, Default)]
pub struct WinitInputTranslator {
    cursor: Pos2,
    modifiers: Modifiers,
}

impl WinitInputTranslator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn modifiers(&self) -> Modifiers {
        self.modifiers
    }

    /// Update tracked keyboard modifiers without queuing any widget event.
    /// Call unconditionally even while the overlay is inactive so a modifier
    /// released while closed never stays stuck when the overlay reopens.
    pub fn on_modifiers_changed(&mut self, modifiers: &winit::event::Modifiers) {
        let state = modifiers.state();
        self.modifiers = Modifiers {
            alt: state.alt_key(),
            ctrl: state.control_key(),
            shift: state.shift_key(),
            mac_cmd: cfg!(target_os = "macos") && state.super_key(),
            command: if cfg!(target_os = "macos") {
                state.super_key()
            } else {
                state.control_key()
            },
        };
    }

    /// Translate one `winit::event::WindowEvent` into zero or more `egui::Event`s.
    ///
    /// When `accept_keyboard` is false (e.g. an input-rebind capture slot is
    /// armed, no text widget has focus, or only the passive HUD is visible),
    /// keyboard text/key events are suppressed so keystrokes never trigger
    /// unfocused buttons/sliders or leak into rebind capture.
    pub fn translate(
        &mut self,
        event: &WindowEvent,
        scale_factor: f32,
        accept_keyboard: bool,
        out: &mut Vec<egui::Event>,
    ) {
        let scale = if scale_factor > 0.0 {
            scale_factor
        } else {
            1.0
        };
        match event {
            WindowEvent::ModifiersChanged(new_mods) => {
                self.on_modifiers_changed(new_mods);
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = Pos2::new(position.x as f32 / scale, position.y as f32 / scale);
                out.push(egui::Event::PointerMoved(self.cursor));
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let button = match button {
                    MouseButton::Left => egui::PointerButton::Primary,
                    MouseButton::Right => egui::PointerButton::Secondary,
                    MouseButton::Middle => egui::PointerButton::Middle,
                    _ => return,
                };
                out.push(egui::Event::PointerButton {
                    pos: self.cursor,
                    button,
                    pressed: *state == ElementState::Pressed,
                    modifiers: self.modifiers,
                });
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let points = match delta {
                    MouseScrollDelta::LineDelta(x, y) => Vec2::new(x * 20.0, y * 20.0),
                    MouseScrollDelta::PixelDelta(p) => Vec2::new(p.x as f32, p.y as f32) / scale,
                };
                out.push(egui::Event::MouseWheel {
                    phase: egui::TouchPhase::Move,
                    unit: egui::MouseWheelUnit::Point,
                    delta: points,
                    modifiers: self.modifiers,
                });
            }
            WindowEvent::KeyboardInput { event, .. } if accept_keyboard => {
                self.translate_key_event(event, out);
            }
            _ => {}
        }
    }

    fn translate_key_event(&self, event: &KeyEvent, out: &mut Vec<egui::Event>) {
        let pressed = event.state == ElementState::Pressed;
        if let Some(egui_key) = map_editing_key(&event.logical_key) {
            out.push(egui::Event::Key {
                key: egui_key,
                physical_key: None,
                pressed,
                repeat: event.repeat,
                modifiers: self.modifiers,
            });
        }
        if pressed && !self.modifiers.command && !self.modifiers.ctrl {
            if let Some(text) = event.text.as_deref() {
                push_printable_text(text, out);
            }
        }
    }
}

/// Push printable Unicode text into egui, stripping control characters and
/// macOS Private Use Area function-key codepoints (`U+E000..=U+F8FF`) so keys
/// like Backspace/Enter/Escape/F-keys never inject stray text.
pub fn push_printable_text(text: &str, out: &mut Vec<egui::Event>) {
    let filtered: String = text
        .chars()
        .filter(|c| !c.is_control() && !('\u{E000}'..='\u{F8FF}').contains(c))
        .collect();
    if !filtered.is_empty() {
        out.push(egui::Event::Text(filtered));
    }
}

fn map_editing_key(key: &Key) -> Option<egui::Key> {
    match key {
        Key::Named(NamedKey::Backspace) => Some(egui::Key::Backspace),
        Key::Named(NamedKey::Delete) => Some(egui::Key::Delete),
        Key::Named(NamedKey::Enter) => Some(egui::Key::Enter),
        Key::Named(NamedKey::Tab) => Some(egui::Key::Tab),
        Key::Named(NamedKey::Escape) => Some(egui::Key::Escape),
        Key::Named(NamedKey::ArrowLeft) => Some(egui::Key::ArrowLeft),
        Key::Named(NamedKey::ArrowRight) => Some(egui::Key::ArrowRight),
        Key::Named(NamedKey::ArrowUp) => Some(egui::Key::ArrowUp),
        Key::Named(NamedKey::ArrowDown) => Some(egui::Key::ArrowDown),
        Key::Named(NamedKey::Home) => Some(egui::Key::Home),
        Key::Named(NamedKey::End) => Some(egui::Key::End),
        // Cmd/Ctrl+A select-all works directly via `Key::A`; Copy/Cut/Paste
        // need explicit `egui::Event::{Copy,Cut,Paste}` + host clipboard
        // plumbing and are deliberately omitted until text-field stages add them.
        Key::Character(s) if s.eq_ignore_ascii_case("a") => Some(egui::Key::A),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn printable_text_filters_control_and_macos_pua_chars() {
        let mut events = Vec::new();
        push_printable_text("AB12-9X\r\n\x08\u{F704}\u{E000}", &mut events);
        assert_eq!(events, vec![egui::Event::Text("AB12-9X".to_owned())]);

        let mut empty = Vec::new();
        push_printable_text("\x08\x1b\r\n\u{F700}", &mut empty);
        assert!(empty.is_empty());
    }

    #[test]
    fn editing_key_mapping_covers_text_field_controls() {
        assert_eq!(
            map_editing_key(&Key::Named(NamedKey::Backspace)),
            Some(egui::Key::Backspace)
        );
        assert_eq!(
            map_editing_key(&Key::Named(NamedKey::Enter)),
            Some(egui::Key::Enter)
        );
        assert_eq!(
            map_editing_key(&Key::Named(NamedKey::ArrowLeft)),
            Some(egui::Key::ArrowLeft)
        );
        assert_eq!(map_editing_key(&Key::Named(NamedKey::F1)), None);
    }
}
