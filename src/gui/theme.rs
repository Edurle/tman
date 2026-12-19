//! Color palette for the desktop viewer, and the one other font it uses.

use gpui::{App, Hsla, SharedString, rgb};

use crate::jobs::JobStatus;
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
    /// Family used for commands and their output, when the machine has one.
    pub mono: Option<SharedString>,
}

/// Monospace families that read well small, best first. The first one the
/// machine has is used; with none, commands are shown in the usual font.
const MONOSPACE: &[&str] = &[
    "JetBrains Mono",
    "Fira Code",
    "Cascadia Code",
    "DejaVu Sans Mono",
    "Liberation Mono",
    "Noto Sans Mono",
    "Ubuntu Sans Mono",
    "Source Code Pro",
    "Menlo",
    "Monaco",
];

fn monospace_family(cx: &App) -> Option<SharedString> {
    let installed = cx.text_system().all_font_names();
    MONOSPACE
        .iter()
        .find(|family| installed.iter().any(|name| name == *family))
        .map(|family| SharedString::from(*family))
}

impl Theme {
    /// A dark palette in the spirit of GitHub's dark theme.
    pub fn dark(cx: &App) -> Theme {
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
            mono: monospace_family(cx),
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

    pub fn job(&self, status: JobStatus) -> Hsla {
        match status {
            JobStatus::Queued => self.gray,
            JobStatus::Running => self.cyan,
            JobStatus::Paused => self.yellow,
            JobStatus::Succeeded => self.green,
            JobStatus::Failed => self.red,
            JobStatus::Cancelled => self.faint,
        }
    }

    /// The priority a job or task has, as the accent it gets; `None` for the
    /// two that get no highlight.
    pub fn priority(&self, priority: Priority) -> Option<Hsla> {
        match priority {
            Priority::High => Some(self.yellow),
            Priority::Urgent => Some(self.red),
            Priority::Low | Priority::Normal => None,
        }
    }

    /// What dims the window behind an overlay.
    pub fn veil(&self) -> Hsla {
        self.bg.opacity(0.8)
    }
}
