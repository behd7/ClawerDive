use crate::coords::PhysicalPoint;
use crate::error::WindowsError;

/// Mouse button used for synthesized clicks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

/// Abstraction over synthesized desktop input.
///
/// The real `SendInput` implementation lives in `win32` on Windows.
pub trait InputController {
    /// Move the cursor to an absolute virtual-desktop physical point.
    fn move_cursor(&mut self, point: PhysicalPoint) -> Result<(), WindowsError>;

    /// Click a mouse button at an absolute virtual-desktop physical point.
    fn click(&mut self, point: PhysicalPoint, button: MouseButton) -> Result<(), WindowsError>;

    /// Type text using Unicode-safe input injection.
    fn type_text(&mut self, text: &str) -> Result<(), WindowsError>;
}
