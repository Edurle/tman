//! Color palette for the desktop viewer.

use gpui::{Hsla, rgb};

use crate::model::{Priority, Status};

#[derive(Debug, Clone)]
pub struct Theme {
    pub bg: Hsla,
    pub panel: Hsla,
    pub border: Hsla,
    pub text: Hsla,
    pub muted: Hsla,
    pub faint: Hsla,
    pub accent: Hsla,
    pub hover: Hsla,
    pub selected: Hsla,
    pub chip: Hsla,
    pub chip_active: Hsla,
    pub error: Hsla,
    pub red: Hsla,
    pub green: Hsla,
    pub yellow: Hsla,
    pub orange: Hsla,
    pub cyan: Hsla,
    pub purple: Hsla,
    pub gray: Hsla,
}

impl Theme {
    /// A dark palette in the spirit of GitHub's dark theme.
    pub fn dark() -> Theme {
        Theme {
            bg: rgb(0x0d1117).into(),
            panel: rgb(0x161b22).into(),
            border: rgb(0x30363d).into(),
            text: rgb(0xe6edf3).into(),
            muted: rgb(0x9198a1).into(),
            faint: rgb(0x6e7681).into(),
            accent: rgb(0x58a6ff).into(),
            hover: rgb(0x1f2630).into(),
            selected: rgb(0x1f3a5f).into(),
            chip: rgb(0x21262d).into(),
            chip_active: rgb(0x1f3a5f).into(),
            error: rgb(0xf85149).into(),
            red: rgb(0xf85149).into(),
            green: rgb(0x3fb950).into(),
            yellow: rgb(0xd29922).into(),
            orange: rgb(0xf0883e).into(),
            cyan: rgb(0x39c5cf).into(),
            purple: rgb(0xbc8cff).into(),
            gray: rgb(0x8b949e).into(),
        }
    }

    pub fn status(&self, status: Status) -> Hsla {
        match status {
            Status::Todo => self.gray,
            Status::Doing => self.cyan,
            Status::Blocked => self.yellow,
            Status::Break => self.orange,
            Status::Done => self.green,
            Status::Cancelled => self.faint,
        }
    }

    /// `None` for normal and low priorities, which get no highlight.
    pub fn priority(&self, priority: Priority) -> Option<Hsla> {
        match priority {
            Priority::High => Some(self.yellow),
            Priority::Urgent => Some(self.red),
            Priority::Low | Priority::Normal => None,
        }
    }
}
