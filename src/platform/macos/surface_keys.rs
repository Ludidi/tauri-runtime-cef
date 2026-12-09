// Copyright 2019-2024 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

//! SurfaceEmbed loses the borrowed AppKit event as input crosses into the guest.
//! Match it before the renderer sees the key, then use it only for the matching
//! browser's unhandled event. AppKit resolves the menu binding and responder.

use std::{
  cell::RefCell,
  collections::VecDeque,
  time::{Duration, Instant},
};

use cef::{
  Browser, CefString, ImplBrowser, ImplFrame, KeyEventType, KeyboardInputEvent,
  sys::cef_event_flags_t,
};
use objc2::{
  MainThreadMarker, Message,
  rc::{Retained, Weak},
};
use objc2_app_kit::{NSApplication, NSEvent, NSEventModifierFlags, NSEventType, NSResponder};

const MAX_PENDING: usize = 32;
const MAX_AGE: Duration = Duration::from_secs(2);

const MODIFIERS: [(NSEventModifierFlags, cef_event_flags_t); 4] = [
  (
    NSEventModifierFlags::Command,
    cef_event_flags_t::EVENTFLAG_COMMAND_DOWN,
  ),
  (
    NSEventModifierFlags::Control,
    cef_event_flags_t::EVENTFLAG_CONTROL_DOWN,
  ),
  (
    NSEventModifierFlags::Option,
    cef_event_flags_t::EVENTFLAG_ALT_DOWN,
  ),
  (
    NSEventModifierFlags::Shift,
    cef_event_flags_t::EVENTFLAG_SHIFT_DOWN,
  ),
];

const MODIFIER_MASK: u32 = cef_event_flags_t::EVENTFLAG_COMMAND_DOWN.0 as u32
  | cef_event_flags_t::EVENTFLAG_CONTROL_DOWN.0 as u32
  | cef_event_flags_t::EVENTFLAG_ALT_DOWN.0 as u32
  | cef_event_flags_t::EVENTFLAG_SHIFT_DOWN.0 as u32;

const MENU_MODIFIERS: u32 = MODIFIER_MASK & !(cef_event_flags_t::EVENTFLAG_SHIFT_DOWN.0 as u32);

struct Target {
  browser: i32,
  frame: String,
  dom_code: u32,
}

struct Pending {
  timestamp: i64,
  modifiers: u32,
  captured: Instant,
  native: MenuKey,
  target: Option<Target>,
}

pub(crate) struct MenuKey {
  event: Retained<NSEvent>,
  responder: Weak<NSResponder>,
}

thread_local! {
  static PENDING: RefCell<VecDeque<Pending>> = const { RefCell::new(VecDeque::new()) };
}

pub(crate) fn remember(event: &NSEvent) {
  if event.r#type() != NSEventType::KeyDown {
    return;
  }
  let flags = event.modifierFlags();
  if !flags.intersects(
    NSEventModifierFlags::Command | NSEventModifierFlags::Control | NSEventModifierFlags::Option,
  ) {
    return;
  }
  // Chromium converts the same AppKit uptime in seconds to whole microseconds.
  let timestamp = (event.timestamp() * 1_000_000.0) as i64;
  if timestamp <= 0 {
    return;
  }
  let Some(responder) = MainThreadMarker::new()
    .and_then(|mtm| event.window(mtm))
    .and_then(|window| window.firstResponder())
  else {
    return;
  };
  let modifiers = MODIFIERS.iter().fold(0, |mask, (native, portable)| {
    if flags.contains(*native) {
      mask | portable.0 as u32
    } else {
      mask
    }
  });
  PENDING.with_borrow_mut(|pending| {
    pending.retain(|key| key.captured.elapsed() < MAX_AGE);
    if pending.iter().any(|key| key.timestamp == timestamp) {
      return;
    }
    if pending.len() == MAX_PENDING {
      pending.pop_front();
    }
    pending.push_back(Pending {
      timestamp,
      modifiers,
      captured: Instant::now(),
      native: MenuKey {
        event: event.retain(),
        responder: Weak::from(&responder),
      },
      target: None,
    });
  });
}

pub(crate) fn bind(browser: &Browser, event: &KeyboardInputEvent) {
  if event.type_ != KeyEventType::RAWKEYDOWN || event.modifiers & MENU_MODIFIERS == 0 {
    return;
  }
  let Some(frame) = focused_frame(browser) else {
    return;
  };
  PENDING.with_borrow_mut(|pending| {
    if let Some(key) = pending.iter_mut().find(|key| matches_event(key, event))
      && key.target.is_none()
    {
      key.target = Some(Target {
        browser: browser.identifier(),
        frame,
        dom_code: event.dom_code,
      });
    }
  });
}

pub(crate) fn take(browser: &Browser, event: &KeyboardInputEvent) -> Option<MenuKey> {
  if event.type_ != KeyEventType::RAWKEYDOWN || event.modifiers & MENU_MODIFIERS == 0 {
    return None;
  }
  let frame = focused_frame(browser)?;
  let browser_id = browser.identifier();
  PENDING.with_borrow_mut(|pending| {
    let index = pending.iter().position(|key| {
      matches_event(key, event)
        && key.target.as_ref().is_some_and(|target| {
          target.browser == browser_id && target.frame == frame && target.dom_code == event.dom_code
        })
    })?;
    pending.remove(index).map(|key| key.native)
  })
}

fn matches_event(key: &Pending, event: &KeyboardInputEvent) -> bool {
  key.timestamp == event.timestamp
    && key.modifiers == event.modifiers & MODIFIER_MASK
    && key.captured.elapsed() < MAX_AGE
}

fn focused_frame(browser: &Browser) -> Option<String> {
  let frame = browser.focused_frame()?;
  (frame.is_valid() != 0 && frame.is_focused() != 0)
    .then(|| CefString::from(&frame.identifier()).to_string())
}

impl MenuKey {
  pub(crate) fn dispatch(self) -> bool {
    let (Some(mtm), Some(responder)) = (MainThreadMarker::new(), self.responder.load()) else {
      return false;
    };
    let app = NSApplication::sharedApplication(mtm);
    if !app.isActive()
      || !app.keyWindow().is_some_and(|window| {
        window.windowNumber() == self.event.windowNumber()
          && window.attachedSheet().is_none()
          && window
            .firstResponder()
            .is_some_and(|current| Retained::as_ptr(&current) == Retained::as_ptr(&responder))
      })
    {
      return false;
    }
    // Asking just the menu avoids sending the key into the renderer a second time.
    app
      .mainMenu()
      .is_some_and(|menu| menu.performKeyEquivalent(&self.event))
  }
}
