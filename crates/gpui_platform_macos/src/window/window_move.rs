//! Moving a window by content the application draws.
//!
//! From macOS 27.2 the window server refuses many drags started with
//! `performWindowDragWithEvent:`. It logs "no client initiated window drag trait gesture to
//! activate for mouse", and AppKit "Window move completed without beginning". The window keeps
//! getting the drag's events then, and follows them here. A drag the window server accepts is
//! left to it, since only that one tiles the window and carries it between Spaces.

use super::MacWindowState;
use objc2::{MainThreadMarker, Message, msg_send, rc::Retained, runtime::AnyObject};
use objc2_app_kit::{NSEvent, NSEventType, NSScreen, NSWindowStyleMask};
use objc2_core_graphics::CGEvent;
use objc2_foundation::{NSPoint, NSRect};
use parking_lot::Mutex;
use std::rc::Rc;

/// Drag events the window server gets to begin moving the window before this does.
const EVENTS_LEFT_TO_SYSTEM: u8 = 3;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct WindowMove {
    /// The press, in window coordinates.
    press: NSPoint,
    /// Where the window was last left. Anywhere else, the window server is moving it.
    origin: NSPoint,
    events: u8,
}

#[derive(Debug, PartialEq)]
enum Step {
    Wait(WindowMove),
    MoveTo(NSPoint),
    LeaveToSystem,
}

impl WindowMove {
    /// `top` is the lower edge of the menu bar on the screen the pointer is on.
    fn step(mut self, frame: NSRect, pointer: NSPoint, top: Option<f64>) -> Step {
        if (frame.origin.x - self.origin.x).abs() > 0.5
            || (frame.origin.y - self.origin.y).abs() > 0.5
        {
            return Step::LeaveToSystem;
        }
        self.events = self.events.saturating_add(1);
        if self.events < EVENTS_LEFT_TO_SYSTEM {
            return Step::Wait(self);
        }
        let y = pointer.y - self.press.y;
        let y = top.map_or(y, |top| y.min(top - frame.size.height));
        Step::MoveTo(NSPoint::new(pointer.x - self.press.x, y))
    }
}

pub(super) fn start(state: &Mutex<MacWindowState>) {
    let (window, press) = {
        let state = state.lock();
        if state.simple_fullscreen_state.is_some() {
            return;
        }
        let Some(press) = state.last_left_mouse_down_event.clone() else {
            log::warn!("start_window_move declined: the left mouse button is not down");
            return;
        };
        (state.native_window().retain(), press)
    };
    let press_event: *const AnyObject = Retained::as_ptr(&press);
    let press_location: NSPoint = unsafe { msg_send![press_event, locationInWindow] };
    let origin = window.frame().origin;
    // The lock is not held: AppKit may call back into the window. The header asks for the
    // original mouse-down event, not the drag event being handled.
    unsafe {
        let _: () = msg_send![&*window, performWindowDragWithEvent: press_event];
    }
    let follows = window.isMovable() && !window.styleMask().contains(NSWindowStyleMask::FullScreen);
    state.lock().window_move = follows.then_some(WindowMove {
        press: press_location,
        origin,
        events: 0,
    });
}

/// Returns whether `event` belonged to a window move, and is not the content's to handle.
pub(super) fn handle_event(state: &Rc<Mutex<MacWindowState>>, event: *mut AnyObject) -> bool {
    let kind: NSEventType = unsafe { msg_send![event, type] };
    let (window, current) = {
        let mut state = state.lock();
        let Some(current) = state.window_move else {
            return false;
        };
        match kind {
            NSEventType::LeftMouseDown | NSEventType::LeftMouseUp => {
                state.window_move = None;
                return false;
            }
            NSEventType::LeftMouseDragged => {}
            _ => return false,
        }
        (state.native_window().retain(), current)
    };
    // SAFETY: AppKit passes the view a live event for the duration of the callback.
    let event = unsafe { &*event.cast::<NSEvent>() };
    let Some(pointer) = pointer_on_screen(event) else {
        return false;
    };
    let next = match current.step(window.frame(), pointer, menu_bar_edge(pointer)) {
        Step::Wait(waiting) => Some(waiting),
        Step::MoveTo(origin) => {
            window.setFrameOrigin(origin);
            Some(WindowMove {
                origin: window.frame().origin,
                events: EVENTS_LEFT_TO_SYSTEM,
                ..current
            })
        }
        Step::LeaveToSystem => None,
    };
    state.lock().window_move = next;
    true
}

/// Where the pointer was at `event`. `locationInWindow` moves with the window, and `mouseLocation`
/// is already ahead of an event that waited in the queue.
fn pointer_on_screen(event: &NSEvent) -> Option<NSPoint> {
    let event: *const CGEvent = unsafe { msg_send![event, CGEvent] };
    let event = unsafe { event.as_ref() }?;
    Some(CGEvent::unflipped_location(Some(event)))
}

fn menu_bar_edge(pointer: NSPoint) -> Option<f64> {
    let marker = MainThreadMarker::new()?;
    NSScreen::screens(marker)
        .iter()
        .find(|screen| holds(screen.frame(), pointer))
        .map(|screen| {
            let visible = screen.visibleFrame();
            visible.origin.y + visible.size.height
        })
}

/// A pointer at the top of a screen reports that screen's upper edge, as `NSMouseInRect` has it.
fn holds(screen: NSRect, pointer: NSPoint) -> bool {
    pointer.x >= screen.origin.x
        && pointer.x < screen.origin.x + screen.size.width
        && pointer.y > screen.origin.y
        && pointer.y <= screen.origin.y + screen.size.height
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_foundation::NSSize;

    const MENU_BAR_EDGE: Option<f64> = Some(949.);

    fn window_at(x: f64, y: f64) -> NSRect {
        NSRect::new(NSPoint::new(x, y), NSSize::new(700., 400.))
    }

    /// The title bar pressed at (350, 385) of a window at (100, 200).
    fn pressed(events: u8) -> WindowMove {
        WindowMove {
            press: NSPoint::new(350., 385.),
            origin: NSPoint::new(100., 200.),
            events,
        }
    }

    #[test]
    fn the_system_gets_the_first_events_and_then_the_press_stays_under_the_pointer() {
        let pointer = NSPoint::new(480., 565.);
        let mut current = pressed(0);
        for events in 1..EVENTS_LEFT_TO_SYSTEM {
            let step = current.step(window_at(100., 200.), pointer, MENU_BAR_EDGE);
            assert_eq!(step, Step::Wait(pressed(events)));
            current = pressed(events);
        }
        assert_eq!(
            current.step(window_at(100., 200.), pointer, MENU_BAR_EDGE),
            Step::MoveTo(NSPoint::new(130., 180.))
        );
    }

    #[test]
    fn a_window_the_system_moves_is_left_to_it() {
        for events in [0, EVENTS_LEFT_TO_SYSTEM] {
            assert_eq!(
                pressed(events).step(
                    window_at(104., 200.),
                    NSPoint::new(480., 565.),
                    MENU_BAR_EDGE
                ),
                Step::LeaveToSystem
            );
        }
    }

    #[test]
    fn a_window_stops_under_the_menu_bar() {
        assert_eq!(
            pressed(EVENTS_LEFT_TO_SYSTEM).step(
                window_at(100., 200.),
                NSPoint::new(450., 981.),
                MENU_BAR_EDGE
            ),
            Step::MoveTo(NSPoint::new(100., 549.))
        );
    }

    #[test]
    fn an_edge_two_screens_share_belongs_to_one() {
        let screen = |x, y| NSRect::new(NSPoint::new(x, y), NSSize::new(1512., 982.));
        let above = NSPoint::new(700., 982.);
        assert!(holds(screen(0., 0.), above) && !holds(screen(0., 982.), above));
        let beside = NSPoint::new(1512., 500.);
        assert!(!holds(screen(0., 0.), beside) && holds(screen(1512., 0.), beside));
    }
}
