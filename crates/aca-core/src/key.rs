//! Keys aca presses in a pane (answering a prompt, interrupting a turn, sending what it pasted): named here, not in any
//! backend's own key syntax; each backend turns them into its own

/// One key press. Only the ones aca presses today
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    /// A plain character: an option number, `y`
    Char(char),
    Enter,
    Escape,
    Up,
    Down,
}
