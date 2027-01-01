//! The window that holds the keyboard while the window overview is open, and
//! what `VoiceOver` finds in it.
//!
//! It is one point large and draws nothing. The panels that show the cards
//! never take the keyboard, so they can fade out after this window gave it
//! back to the app the user picked.

use std::cell::{Cell, RefCell};

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject};
use objc2::{
    AnyThread as _, DefinedClass as _, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    sel,
};
use objc2_app_kit::{
    NSAccessibility as _, NSAccessibilityButtonRole, NSAccessibilityCustomAction,
    NSAccessibilityElement, NSAccessibilityFocusedUIElementChangedNotification,
    NSAccessibilityListRole, NSAccessibilityPostNotification, NSAccessibilityRadioButtonRole,
    NSAccessibilityTabButtonSubrole, NSBackingStoreType, NSColor, NSEvent, NSEventModifierFlags,
    NSPanel, NSView, NSWindowAnimationBehavior, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_foundation::{NSArray, NSNumber, NSPoint, NSRect, NSSize, NSString};

use super::spoken::{Part, Spoken};
use crate::ecs::overview::Input;
use crate::events::{Event, EventSender};
use crate::platform::cocoa_ui::{OverlayLevel, cocoa_frame};
use crate::platform::input::overview_key_input;

fn send(events: &EventSender, input: Input) {
    _ = events.send(Event::Overview(input));
}

struct PartIvars {
    part: Part,
    events: EventSender,
}

define_class!(
    // SAFETY: `NSAccessibilityElement` may be subclassed, and the class does
    // not implement `Drop`.
    #[unsafe(super(NSAccessibilityElement))]
    #[thread_kind = MainThreadOnly]
    #[name = "PaneruOverviewPartElement"]
    #[ivars = PartIvars]
    struct PartElement;

    // SAFETY: the protocol has no further conditions.
    unsafe impl NSObjectProtocol for PartElement {}

    impl PartElement {
        #[unsafe(method(closeDesktop))]
        fn close_desktop(&self) -> bool {
            let ivars = self.ivars();
            let close = ivars.part.close();
            close.map(|close| send(&ivars.events, close)).is_some()
        }

        #[unsafe(method(accessibilityPerformPress))]
        fn press(&self) -> bool {
            let ivars = self.ivars();
            send(&ivars.events, ivars.part.press());
            true
        }

        #[unsafe(method(setAccessibilityFocused:))]
        fn set_focused(&self, focused: bool) {
            let ivars = self.ivars();
            if focused && let Part::Card(window) = ivars.part {
                send(&ivars.events, Input::Select(window));
            }
        }
    }
);

impl PartElement {
    /// The element of `part` in `view`. A stop is a tab, so that `VoiceOver` says
    /// which one is selected.
    fn new(
        mtm: MainThreadMarker,
        part: Part,
        events: EventSender,
        view: &KeyView,
    ) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(PartIvars { part, events });
        // SAFETY: `init` takes a freshly allocated object.
        let this: Retained<Self> = unsafe { msg_send![super(this), init] };
        if matches!(part, Part::Stop(..)) {
            // SAFETY: plain reads of constants.
            let (role, subrole) = unsafe {
                (
                    NSAccessibilityRadioButtonRole,
                    NSAccessibilityTabButtonSubrole,
                )
            };
            this.setAccessibilityRole(Some(role));
            this.setAccessibilitySubrole(Some(subrole));
        } else {
            // SAFETY: a plain read of a constant.
            this.setAccessibilityRole(Some(unsafe { NSAccessibilityButtonRole }));
        }
        // SAFETY: the parent is an accessibility element, and outlives this one,
        // which goes when `Keys` does.
        unsafe { this.setAccessibilityParent(Some(view)) };
        this
    }

    /// Offers the action `name`, which closes this desktop, or none.
    fn offer_to_close(&self, name: Option<&str>) {
        let offers = self
            .accessibilityCustomActions()
            .is_some_and(|actions| !actions.is_empty());
        if offers == name.is_some() {
            return;
        }
        let actions = name.map(|name| {
            // SAFETY: `closeDesktop` takes nothing and returns a `BOOL`, and the
            // action does not keep its target.
            let action = unsafe {
                NSAccessibilityCustomAction::initWithName_target_selector(
                    NSAccessibilityCustomAction::alloc(),
                    &NSString::from_str(name),
                    ProtocolObject::from_ref(self),
                    sel!(closeDesktop),
                )
            };
            NSArray::from_retained_slice(&[action])
        });
        self.setAccessibilityCustomActions(actions.as_deref());
    }
}

struct ViewIvars {
    events: EventSender,
    selected: RefCell<Option<Retained<PartElement>>>,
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

pub(super) struct Keys {
    mtm: MainThreadMarker,
    events: EventSender,
    panel: Retained<KeyPanel>,
    view: Retained<KeyView>,
    parts: Vec<Retained<PartElement>>,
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
            parts: Vec::new(),
        }
    }

    pub(super) fn take_keyboard(&self) {
        self.panel.makeKeyAndOrderFront(None);
    }

    /// Tells `VoiceOver` about `parts`, and moves it to `focus` when that is
    /// another one than before. A part that stays keeps its element, so that
    /// `VoiceOver` stays on it, too.
    pub(super) fn describe(&mut self, parts: &[Spoken], focus: Option<Part>) {
        let known = self.parts.iter().map(|element| element.ivars().part);
        if !known.eq(parts.iter().map(|spoken| spoken.part)) {
            let element = |spoken: &Spoken| {
                let mut old = self.parts.iter();
                old.find(|element| element.ivars().part == spoken.part)
                    .cloned()
                    .unwrap_or_else(|| {
                        PartElement::new(self.mtm, spoken.part, self.events.clone(), &self.view)
                    })
            };
            self.parts = parts.iter().map(element).collect();
            let children = self.parts.iter().map(|element| -> &AnyObject { element });
            let children = children.collect::<Vec<_>>();
            // SAFETY: every child is an accessibility element.
            unsafe {
                self.view
                    .setAccessibilityChildren(Some(&NSArray::from_slice(&children)));
            }
        }
        for (element, spoken) in self.parts.iter().zip(parts) {
            element.setAccessibilityLabel(Some(&NSString::from_str(&spoken.label)));
            element.setAccessibilityFrame(cocoa_frame(self.mtm, spoken.frame));
            element.offer_to_close(spoken.close.as_deref());
            if matches!(spoken.part, Part::Stop(..)) {
                let value = NSNumber::new_bool(spoken.in_view);
                // SAFETY: the value of a tab is a number.
                unsafe { element.setAccessibilityValue(Some(&value)) };
            }
        }
        let mut elements = self.parts.iter();
        let focus = elements.find(|element| Some(element.ivars().part) == focus);
        let was = self.view.ivars().selected.replace(focus.cloned());
        let was = was.map(|element| element.ivars().part);
        if let Some(focus) = focus.filter(|focus| was != Some(focus.ivars().part)) {
            // SAFETY: the element is valid, and the name is a constant.
            unsafe {
                NSAccessibilityPostNotification(
                    focus,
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
