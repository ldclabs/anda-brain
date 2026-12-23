//! A valid request a Space cannot take right now.

/// Told apart from a wrong request by type, so a channel can answer "retry
/// later" instead of "fix your input". The display text is the message (and,
/// for `memory_change_pending`, the code) callers have always received.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unavailable {
    /// The Space is closing or closed; the next request opens it again.
    Closing(&'static str),
    /// Single-flight work already holds the slot this request needs.
    Busy(&'static str),
    /// A restart must wait for this conversation to finish.
    FormationBusy(u64),
}

impl Unavailable {
    pub(crate) const CLOSED: Self = Self::Closing("space is closed");
    pub(crate) const MEMORY_CHANGE_PENDING: Self = Self::Busy("memory_change_pending");
}

impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Closing(message) | Self::Busy(message) => f.write_str(message),
            Self::FormationBusy(id) => {
                write!(f, "FormationAgent is already processing conversation {id}")
            }
        }
    }
}

impl std::error::Error for Unavailable {}
