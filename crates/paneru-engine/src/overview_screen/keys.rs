//! The window that holds the keyboard while the window overview is open, and
//! what `VoiceOver` finds in it.
//!
//! It is one point large and draws nothing. The panels that show the cards
//! never take the keyboard, so they can fade out after this window gave it
//! back to the app the user picked.

use std::cell::{Cell, RefCell};

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{DefinedClass as _, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSAccessibility as _, NSAccessibilityButtonRole, NSAccessibilityElement,
    NSAccessibilityFocusedUIElementChangedNotification, NSAccessibilityListRole,
    NSAccessibilityPostNotification, NSBackingStoreType, NSColor, NSEvent, NSEventModifierFlags,
    NSPanel, NSView, NSWindowAnimationBehavior, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_foundation::{NSArray, NSPoint, NSRect, NSSize, NSString};

use crate::ecs::overview::Input;
use crate::events::{Event, EventSender};
use crate::platform::WinID;
use crate::platform::cocoa_ui::OverlayLevel;
use crate::platform::input::overview_key_input;

fn send(events: &EventSender, input: Input) {
    _ = events.send(Event::Overview(input));
}

struct CardIvars {
    window: WinID,
    events: EventSender,
}

define_class!(
    // SAFETY: `NSAccessibilityElement` may be subclassed, and the class does
    // not implement `Drop`.
    #[unsafe(super(NSAccessibilityElement))]
    #[thread_kind = MainThreadOnly]
    #[name = "PaneruOverviewCardElement"]
    #[ivars = CardIvars]
    struct CardElement;

    impl CardElement {
        #[unsafe(method(accessibilityPerformPress))]
        fn press(&self) -> bool {
            let ivars = self.ivars();
            send(&ivars.events, Input::Press(ivars.window));
            true
        }

        #[unsafe(method(setAccessibilityFocused:))]
        fn set_focused(&self, focused: bool) {
            if focused {
                let ivars = self.ivars();
                send(&ivars.events, Input::Select(ivars.window));
            }
        }
    }
);

impl CardElement {
    fn new(mtm: MainThreadMarker, window: WinID, events: EventSender) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(CardIvars { window, events });
        // SAFETY: `init` takes a freshly allocated object.
        unsafe { msg_send![super(this), init] }
    }
}

struct ViewIvars {
    events: EventSender,
    selected: RefCell<Option<Retained<CardElement>>>,
}

define_class!(
    // SAFETY: `NSView` may be subclassed, and the class does not implement
    // `Drop`.
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "PaneruOverviewKeyView"]
    #[ivars = ViewIvars]
    struct KeyView;

    impl KeyView {
        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }

        /// The event tap takes keys before they get here, except while an app
        /// asks for secure input. The others stop here.
        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            let held = NSEventModifierFlags::Command
                | NSEventModifierFlags::Control
                | NSEventModifierFlags::Option
                | NSEventModifierFlags::Shift;
            if event.modifierFlags().intersects(held) {
                return;
            }
            if let Some(input) = overview_key_input(i64::from(event.keyCode()))
                && (matches!(input, Input::Step(_)) || !event.isARepeat())
            {
                send(&self.ivars().events, input);
            }
        }

        #[unsafe(method_id(accessibilityFocusedUIElement))]
        fn focused_element(&self) -> Option<Retained<AnyObject>> {
            self.ivars()
                .selected
                .borrow()
                .clone()
                .map(|element| Retained::into_super(element).into())
        }
    }
);

struct PanelIvars {
    events: EventSender,
    /// The overview is giving the keyboard back itself.
    done: Cell<bool>,
}

define_class!(
    // SAFETY: `NSPanel` may be subclassed, and the class does not implement
    // `Drop`.
    #[unsafe(super(NSPanel))]
    #[thread_kind = MainThreadOnly]
    #[name = "PaneruOverviewKeyPanel"]
    #[ivars = PanelIvars]
    struct KeyPanel;

    impl KeyPanel {
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key(&self) -> bool {
            true
        }

        /// Another app or window took the keyboard: Spotlight, which the
        /// overview would be in the way of, or an app on another desktop.
        #[unsafe(method(resignKeyWindow))]
        fn resign_key(&self) {
            // SAFETY: calls the method this one overrides.
            let () = unsafe { msg_send![super(self), resignKeyWindow] };
            if !self.ivars().done.get() {
                send(&self.ivars().events, Input::LostKeyboard);
            }
        }
    }
);

/// A card as `VoiceOver` reads it.
pub(super) struct SpokenCard {
    pub(super) window: WinID,
    pub(super) label: String,
    /// In Cocoa screen coordinates.
    pub(super) frame: NSRect,
}

pub(super) struct Keys {
    mtm: MainThreadMarker,
    events: EventSender,
    panel: Retained<KeyPanel>,
    view: Retained<KeyView>,
    cards: Vec<Retained<CardElement>>,
}

impl Keys {
    /// Takes the keyboard. `at` is a point on a display, in Cocoa screen
    /// coordinates.
    pub(super) fn new(mtm: MainThreadMarker, events: EventSender, at: NSPoint) -> Self {
        let frame = NSRect::new(at, NSSize::new(1.0, 1.0));
        let panel = KeyPanel::alloc(mtm).set_ivars(PanelIvars {
            events: events.clone(),
            done: Cell::new(false),
        });
        // SAFETY: the panel's initializer, on a freshly allocated object.
        let panel: Retained<KeyPanel> = unsafe {
            msg_send![
                super(panel),
                initWithContentRect: frame,
                styleMask: NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
                backing: NSBackingStoreType::Buffered,
                defer: false,
            ]
        };
        // SAFETY: `Retained` owns the panel, so AppKit must not release it.
        unsafe { panel.setReleasedWhenClosed(false) };
        panel.setOpaque(false);
        panel.setBackgroundColor(Some(&NSColor::clearColor()));
        panel.setHasShadow(false);
        panel.setHidesOnDeactivate(false);
        panel.setAnimationBehavior(NSWindowAnimationBehavior::None);
        panel.setLevel(OverlayLevel::Overview.window_level());
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::Transient
                | NSWindowCollectionBehavior::IgnoresCycle
                | NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary,
        );
        let view = KeyView::alloc(mtm).set_ivars(ViewIvars {
            events: events.clone(),
            selected: RefCell::new(None),
        });
        // SAFETY: the view's initializer, on a freshly allocated object.
        let view: Retained<KeyView> = unsafe {
            msg_send![super(view), initWithFrame: NSRect::new(NSPoint::ZERO, frame.size)]
        };
        view.setAccessibilityElement(true);
        // SAFETY: a plain read of a constant.
        view.setAccessibilityRole(Some(unsafe { NSAccessibilityListRole }));
        panel.setContentView(Some(&view));
        panel.makeFirstResponder(Some(&view));
        Self {
            mtm,
            events,
            panel,
            view,
            cards: Vec::new(),
        }
    }

    pub(super) fn take_keyboard(&self) {
        self.panel.makeKeyAndOrderFront(None);
    }

    /// Tells `VoiceOver` about the cards, and moves it to the selected one.
    pub(super) fn describe(&mut self, cards: &[SpokenCard], selected: Option<WinID>) {
        let known = self.cards.iter().map(|card| card.ivars().window);
        let rebuilt = !known.eq(cards.iter().map(|card| card.window));
        if rebuilt {
            self.cards = cards
                .iter()
                .map(|card| CardElement::new(self.mtm, card.window, self.events.clone()))
                .collect();
            for card in &self.cards {
                // SAFETY: a plain read of a constant.
                card.setAccessibilityRole(Some(unsafe { NSAccessibilityButtonRole }));
                // SAFETY: the parent is an accessibility element, and outlives
                // the card, which goes when `Keys` does.
                unsafe { card.setAccessibilityParent(Some(&self.view)) };
            }
            let children = self
                .cards
                .iter()
                .map(|card| -> &AnyObject { card })
                .collect::<Vec<_>>();
            // SAFETY: every child is an accessibility element.
            unsafe {
                self.view
                    .setAccessibilityChildren(Some(&NSArray::from_slice(&children)));
            }
        }
        for (element, card) in self.cards.iter().zip(cards) {
            element.setAccessibilityLabel(Some(&NSString::from_str(&card.label)));
            element.setAccessibilityFrame(card.frame);
        }
        let focus = self
            .cards
            .iter()
            .find(|card| Some(card.ivars().window) == selected)
            .cloned();
        let moved = {
            let shown = self.view.ivars().selected.borrow();
            rebuilt || shown.as_ref().map(|card| card.ivars().window) != selected
        };
        self.view.ivars().selected.replace(focus.clone());
        if let Some(focus) = focus.filter(|_| moved) {
            // SAFETY: the element is valid, and the name is a constant.
            unsafe {
                NSAccessibilityPostNotification(
                    &focus,
                    NSAccessibilityFocusedUIElementChangedNotification,
                );
            }
        }
    }
}

impl Drop for Keys {
    fn drop(&mut self) {
        self.panel.ivars().done.set(true);
        self.panel.orderOut(None);
    }
}
