//! The window's own frame. Under a compositor that draws no title bar of its
//! own — GNOME on Wayland is one — the window draws it: a bar to drag the
//! window by, with the buttons that minimize, maximize and close it; edges to
//! resize it by; and, while it floats, rounded corners and a shadow.

use gpui::{
    AnyElement, App, BoxShadow, ClickEvent, Context, CursorStyle, Decorations, Div,
    InteractiveElement as _, MouseButton, Pixels, Point, ResizeEdge, Size, Stateful,
    StatefulInteractiveElement as _, Tiling, Window, WindowControls, black, div, point, prelude::*,
    px, size, svg,
};

use super::TaskApp;
use crate::gui::render::tip;
use crate::gui::theme::Theme;

/// Room left around the window for its shadow, on each edge that is free.
pub(super) const MARGIN: Pixels = px(14.);

/// How far in from a free corner a press resizes in both directions.
const CORNER: Pixels = px(24.);

/// The corner radius of a free corner.
pub(super) const RADIUS: Pixels = px(10.);

/// How tall the title bar is, decorations or none.
pub(super) const HEADER: Pixels = px(46.);

/// How big a title bar button is, how large the mark in it, and the room
/// around one.
const BUTTON: Size<Pixels> = size(px(34.), px(26.));
const MARK: Pixels = px(12.);
const BUTTON_GAP: Pixels = px(2.);
/// Between the window's border and the last button.
pub(super) const BUTTON_EDGE: Pixels = px(6.);

/// The marks of the title bar buttons, ten points square. Each is drawn as a
/// mask, in whatever color the element takes.
const MINIMIZE: &[u8] =
    br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><path d="M1 5h8v1H1z"/></svg>"#;
const MAXIMIZE: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><path fill-rule="evenodd" d="M1 1h8v8H1zm1 1v6h6V2z"/></svg>"#;
const RESTORE: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><path d="M3 1h6v6H8V2H3z"/><path fill-rule="evenodd" d="M1 3h6v6H1zm1 1v4h4V4z"/></svg>"#;
const CLOSE: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><path fill="none" stroke="#000" stroke-width="1.4" stroke-linecap="round" d="M1.6 1.6l6.8 6.8M8.4 1.6L1.6 8.4"/></svg>"##;

/// What a press on the window's own frame asks of it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Ask {
    Minimize,
    /// Maximize the window, or put it back.
    Zoom,
    Close,
    /// Move the window by its bar.
    Drag,
    Resize(ResizeEdge),
    /// The compositor's menu of the window, opened at a point of it.
    Menu(Point<Pixels>),
}

/// The frame around the window's content: none, when the platform draws a
/// title bar of its own, or the window's own. A maximized window, or one
/// tiled against an edge of the screen, has no margin, border or rounding on
/// that edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Frame {
    /// Whether the window draws its own title bar.
    pub own: bool,
    /// Which edges are taken by the screen.
    tiling: Tiling,
}

impl Frame {
    /// The frame of a window that reports `decorations`, or of `forced`
    /// when a test or a snapshot draws one the platform would not give.
    pub(crate) fn new(decorations: Decorations, forced: Option<Decorations>) -> Frame {
        match forced.unwrap_or(decorations) {
            Decorations::Server => Frame {
                own: false,
                tiling: Tiling::default(),
            },
            Decorations::Client { tiling } => Frame { own: true, tiling },
        }
    }

    /// What the platform is told lies outside the window proper: its shadow.
    pub(crate) fn inset(&self) -> Pixels {
        if self.own { MARGIN } else { px(0.) }
    }

    /// Room for the shadow on the left of the content; none on an edge that
    /// is not free.
    pub(crate) fn left(&self) -> Pixels {
        self.room(self.tiling.left)
    }

    pub(crate) fn right(&self) -> Pixels {
        self.room(self.tiling.right)
    }

    pub(crate) fn top(&self) -> Pixels {
        self.room(self.tiling.top)
    }

    pub(crate) fn bottom(&self) -> Pixels {
        self.room(self.tiling.bottom)
    }

    /// Where the content starts in the window.
    pub(crate) fn origin(&self) -> Point<Pixels> {
        point(self.left(), self.top())
    }

    /// Whether each edge is free, and so drawn with a border.
    pub(crate) fn free_top(&self) -> bool {
        self.free(self.tiling.top)
    }

    pub(crate) fn free_bottom(&self) -> bool {
        self.free(self.tiling.bottom)
    }

    pub(crate) fn free_left(&self) -> bool {
        self.free(self.tiling.left)
    }

    pub(crate) fn free_right(&self) -> bool {
        self.free(self.tiling.right)
    }

    /// Whether the window floats, with no edge against the screen: then it
    /// casts a shadow.
    pub(crate) fn floating(&self) -> bool {
        self.own && !self.tiling.is_tiled()
    }

    /// Whether each corner is rounded, which takes both its edges free.
    pub(crate) fn corner_tl(&self) -> bool {
        self.free(self.tiling.top) && self.free(self.tiling.left)
    }

    pub(crate) fn corner_tr(&self) -> bool {
        self.free(self.tiling.top) && self.free(self.tiling.right)
    }

    pub(crate) fn corner_bl(&self) -> bool {
        self.free(self.tiling.bottom) && self.free(self.tiling.left)
    }

    pub(crate) fn corner_br(&self) -> bool {
        self.free(self.tiling.bottom) && self.free(self.tiling.right)
    }

    fn free(&self, tiled: bool) -> bool {
        self.own && !tiled
    }

    fn room(&self, tiled: bool) -> Pixels {
        if self.free(tiled) { MARGIN } else { px(0.) }
    }

    /// Where a press resizes the window: every free edge, and every corner
    /// whose two edges are free.
    pub(crate) fn resizes(&self) -> Vec<ResizeEdge> {
        use ResizeEdge::*;
        let (top, bottom, left, right) = (
            self.free_top(),
            self.free_bottom(),
            self.free_left(),
            self.free_right(),
        );
        let mut edges = Vec::with_capacity(8);
        for (free, edge) in [
            (top, Top),
            (bottom, Bottom),
            (left, Left),
            (right, Right),
            (top && left, TopLeft),
            (top && right, TopRight),
            (bottom && left, BottomLeft),
            (bottom && right, BottomRight),
        ] {
            if free {
                edges.push(edge);
            }
        }
        edges
    }

    /// A strip for each of `resizes`, where that press is taken.
    pub(super) fn strips(&self, cx: &mut Context<TaskApp>) -> Vec<AnyElement> {
        self.resizes()
            .into_iter()
            .map(|edge| strip(edge, self, cx))
            .collect()
    }
}

/// The name of a resize strip, from its edge.
fn strip_name(edge: ResizeEdge) -> &'static str {
    match edge {
        ResizeEdge::Top => "resize-top",
        ResizeEdge::Bottom => "resize-bottom",
        ResizeEdge::Left => "resize-left",
        ResizeEdge::Right => "resize-right",
        ResizeEdge::TopLeft => "resize-corner-tl",
        ResizeEdge::TopRight => "resize-corner-tr",
        ResizeEdge::BottomLeft => "resize-corner-bl",
        ResizeEdge::BottomRight => "resize-corner-br",
    }
}

/// A strip along `edge`, where a press starts a resize from that edge: in
/// the margin of a free edge, and a square set in over a free corner.
fn strip(edge: ResizeEdge, frame: &Frame, cx: &mut Context<TaskApp>) -> AnyElement {
    // Where an edge's strip stops short of a corner that has a square of its own.
    let corner = |free: bool| if free { CORNER } else { px(0.) };
    let (top, bottom, left, right) = (
        corner(frame.free_top()),
        corner(frame.free_bottom()),
        corner(frame.free_left()),
        corner(frame.free_right()),
    );
    let place = move |strip: Stateful<Div>| match edge {
        ResizeEdge::Top => strip.top_0().left(left).right(right).h(MARGIN),
        ResizeEdge::Bottom => strip.bottom_0().left(left).right(right).h(MARGIN),
        ResizeEdge::Left => strip.left_0().top(top).bottom(bottom).w(MARGIN),
        ResizeEdge::Right => strip.right_0().top(top).bottom(bottom).w(MARGIN),
        ResizeEdge::TopLeft => strip.top_0().left_0().w(CORNER).h(CORNER),
        ResizeEdge::TopRight => strip.top_0().right_0().w(CORNER).h(CORNER),
        ResizeEdge::BottomLeft => strip.bottom_0().left_0().w(CORNER).h(CORNER),
        ResizeEdge::BottomRight => strip.bottom_0().right_0().w(CORNER).h(CORNER),
    };
    div()
        .id(strip_name(edge))
        .absolute()
        .cursor(match edge {
            ResizeEdge::Top | ResizeEdge::Bottom => CursorStyle::ResizeUpDown,
            ResizeEdge::Left | ResizeEdge::Right => CursorStyle::ResizeLeftRight,
            ResizeEdge::TopLeft | ResizeEdge::BottomRight => CursorStyle::ResizeUpLeftDownRight,
            ResizeEdge::TopRight | ResizeEdge::BottomLeft => CursorStyle::ResizeUpRightDownLeft,
        })
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, window, _| this.ask(Ask::Resize(edge), window)),
        )
        .map(place)
        .into_any_element()
}

/// The shadow of a floating window. It fits in the margin, which is what the
/// compositor leaves around the window.
pub(super) fn shadow() -> Vec<BoxShadow> {
    vec![BoxShadow::new(px(0.), px(3.), black().opacity(0.6)).blur_radius(px(9.))]
}

/// The buttons of the title bar, each only where the compositor can do what
/// it stands for.
pub(super) fn window_buttons(
    controls: WindowControls,
    maximized: bool,
    theme: &Theme,
    cx: &mut Context<TaskApp>,
) -> AnyElement {
    div()
        .flex_shrink_0()
        .flex()
        .flex_row()
        .items_center()
        .gap(BUTTON_GAP)
        .when(controls.minimize, |this| {
            this.child(window_button(
                "window-minimize",
                MINIMIZE,
                "Minimize",
                false,
                theme,
                cx.listener(|this, _, window, _| this.ask(Ask::Minimize, window)),
            ))
        })
        .when(controls.maximize, |this| {
            this.child(window_button(
                "window-maximize",
                if maximized { RESTORE } else { MAXIMIZE },
                if maximized { "Restore" } else { "Maximize" },
                false,
                theme,
                cx.listener(|this, _, window, _| this.ask(Ask::Zoom, window)),
            ))
        })
        // Every window can be closed, whatever the compositor says of the rest.
        .child(window_button(
            "window-close",
            CLOSE,
            "Close   ctrl-q",
            true,
            theme,
            cx.listener(|this, _, window, _| this.ask(Ask::Close, window)),
        ))
        .into_any_element()
}

/// A title bar button: a mark that lightens a little under the pointer, on a
/// background that shows then. The close button's turns red. A press on it
/// is not a press on the bar, so it does not start moving the window.
fn window_button(
    id: &'static str,
    icon: &'static [u8],
    hint: &str,
    danger: bool,
    theme: &Theme,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let background = if danger { theme.red } else { theme.hover };
    let mark = if danger { theme.text } else { theme.muted };
    div()
        .id(id)
        .w(BUTTON.width)
        .h(BUTTON.height)
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded_md()
        .cursor_pointer()
        .hover(move |style| style.bg(background))
        .tooltip(tip(hint))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(on_click)
        .child(svg().data(icon).size(MARK).text_color(mark).flex_shrink_0())
        .into_any_element()
}

/// The middle of a title bar button in a window `width` points wide,
/// counting `from_right`: the close button is the first, when there is one.
#[cfg(test)]
pub(super) fn button_center(frame: &Frame, width: Pixels, from_right: usize) -> Point<Pixels> {
    let right = width - frame.right() - px(1.) - BUTTON_EDGE;
    let step = BUTTON.width + BUTTON_GAP;
    point(
        right - BUTTON.width / 2. - from_right as f32 * step,
        frame.origin().y + px(1.) + HEADER / 2.,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_follows_the_decorations_and_the_edges_taken() {
        let server = Frame::new(Decorations::Server, None);
        assert!(!server.own);
        assert_eq!(server.inset(), px(0.));
        assert_eq!(server.origin(), point(px(0.), px(0.)));
        assert!(server.resizes().is_empty(), "nothing to resize by");

        let floating = Frame::new(
            Decorations::Client {
                tiling: Tiling::default(),
            },
            None,
        );
        assert!(floating.own);
        assert_eq!(floating.inset(), MARGIN);
        assert_eq!(floating.origin(), point(MARGIN, MARGIN));
        assert!(floating.corner_tl() && floating.corner_tr());
        assert!(floating.corner_bl() && floating.corner_br());
        // Four edges and four corners.
        assert_eq!(
            floating.resizes(),
            [
                ResizeEdge::Top,
                ResizeEdge::Bottom,
                ResizeEdge::Left,
                ResizeEdge::Right,
                ResizeEdge::TopLeft,
                ResizeEdge::TopRight,
                ResizeEdge::BottomLeft,
                ResizeEdge::BottomRight,
            ]
        );

        // Tiled to the left of the screen: that edge is flush.
        let snapped = Frame::new(
            Decorations::Client {
                tiling: Tiling {
                    left: true,
                    ..Tiling::default()
                },
            },
            None,
        );
        assert_eq!(snapped.left(), px(0.));
        assert_eq!(snapped.right(), MARGIN);
        assert!(snapped.corner_tr() && snapped.corner_br());
        assert!(!snapped.corner_tl() && !snapped.corner_bl());
        // No left edge, no left corners.
        assert_eq!(
            snapped.resizes(),
            [
                ResizeEdge::Top,
                ResizeEdge::Bottom,
                ResizeEdge::Right,
                ResizeEdge::TopRight,
                ResizeEdge::BottomRight,
            ]
        );

        // What a test forces wins over what the platform says.
        let forced = Frame::new(Decorations::Server, Some(Decorations::Server));
        assert!(!forced.own);
    }

    #[test]
    fn the_title_bar_buttons_are_counted_from_the_right() {
        let frame = Frame::new(
            Decorations::Client {
                tiling: Tiling::default(),
            },
            None,
        );
        let (close, maximize, minimize) = (
            button_center(&frame, px(1320.), 0),
            button_center(&frame, px(1320.), 1),
            button_center(&frame, px(1320.), 2),
        );
        assert_eq!(close.x, px(1320. - 14. - 1. - 6. - 17.));
        // 34 wide, 2 apart.
        assert_eq!(close.x - maximize.x, px(36.));
        assert_eq!(maximize.x - minimize.x, px(36.));
        assert_eq!(close.y, px(14. + 1. + 23.));
    }
}
