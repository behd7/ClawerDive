use crate::coords::PhysicalPoint;
use crate::error::WindowsError;

/// Compact snapshot of an interactive UI Automation control.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiaControlSnapshot {
    pub name: String,
    pub control_type: String,
    /// Physical bounds as `(top_left, bottom_right)` on the virtual desktop.
    pub bounds: (PhysicalPoint, PhysicalPoint),
    pub is_enabled: bool,
}

/// Abstraction over Windows UI Automation tree queries.
///
/// The real UIA implementation lives in `win32` on Windows.
pub trait UiaProvider {
    /// Return up to `limit` visible interactive controls of the foreground window.
    fn foreground_controls(&self, limit: usize) -> Result<Vec<UiaControlSnapshot>, WindowsError>;
}
