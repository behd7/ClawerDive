//! Windows-specific Win32/UIA/SendInput implementations.
//!
//! Phase 0 only provides placeholders; Phase 1/2 add the real implementations.

use crate::coords::PhysicalPoint;
use crate::error::WindowsError;
use crate::input::{InputController, MouseButton};
use crate::uia::{UiaControlSnapshot, UiaProvider};

/// Placeholder Win32 input controller; real `SendInput` arrives in Phase 1.
#[derive(Debug, Default)]
pub struct Win32InputController;

impl InputController for Win32InputController {
    fn move_cursor(&mut self, _point: PhysicalPoint) -> Result<(), WindowsError> {
        Err(WindowsError::Unsupported(
            "SendInput is not implemented in Phase 0".to_owned(),
        ))
    }

    fn click(&mut self, _point: PhysicalPoint, _button: MouseButton) -> Result<(), WindowsError> {
        Err(WindowsError::Unsupported(
            "SendInput is not implemented in Phase 0".to_owned(),
        ))
    }

    fn type_text(&mut self, _text: &str) -> Result<(), WindowsError> {
        Err(WindowsError::Unsupported(
            "SendInput is not implemented in Phase 0".to_owned(),
        ))
    }
}

/// Placeholder UIA provider; real UI Automation arrives in Phase 1/2.
#[derive(Debug, Default)]
pub struct Win32UiaProvider;

impl UiaProvider for Win32UiaProvider {
    fn foreground_controls(&self, _limit: usize) -> Result<Vec<UiaControlSnapshot>, WindowsError> {
        Err(WindowsError::Unsupported(
            "UI Automation is not implemented in Phase 0".to_owned(),
        ))
    }
}
