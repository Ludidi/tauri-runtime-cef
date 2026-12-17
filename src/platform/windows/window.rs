// Copyright 2019-2024 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

use std::num::NonZeroU32;

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use tauri_runtime::{Icon, ProgressBarState, ProgressBarStatus};
use tauri_utils::config::Color;
use windows::Win32::{
  Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
  Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
  System::Com::{CLSCTX_SERVER, CoCreateInstance},
  UI::{
    Input::KeyboardAndMouse::{EnableWindow, GetActiveWindow, IsWindowEnabled},
    Shell::{
      DefSubclassProc, ITaskbarList3, RemoveWindowSubclass, SetWindowSubclass, TBPF_ERROR,
      TBPF_INDETERMINATE, TBPF_NOPROGRESS, TBPF_NORMAL, TBPF_PAUSED, TaskbarList,
    },
    WindowsAndMessaging::{
      DestroyIcon, IsIconic, IsWindowVisible, SIZE_MINIMIZED, WM_ACTIVATE, WM_NCDESTROY,
      WM_SHOWWINDOW, WM_SIZE,
    },
  },
};

use crate::{window::AppWindow, window_handle::SoftbufferWindowHandle};

use super::icon::icon_to_hicon;

// A windowed CEF browser owns a child HWND. Its keyboard focus changes
// independently of activation of the top-level window on this UI thread.
fn is_active_host(hwnd: HWND) -> bool {
  unsafe {
    GetActiveWindow() == hwnd && IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool()
  }
}

impl AppWindow {
  pub(crate) fn host_focused(&self) -> bool {
    is_active_host(self.hwnd())
  }

  pub(crate) fn observe_activation<F: Fn() + 'static>(
    &self,
    notify: F,
  ) -> tauri_runtime::Result<()> {
    unsafe extern "system" fn observe<F: Fn()>(
      hwnd: HWND,
      msg: u32,
      wparam: WPARAM,
      lparam: LPARAM,
      id: usize,
      data: usize,
    ) -> LRESULT {
      // The subclass owns the callback until the HWND is destroyed. Only
      // enqueue events here: application code must not re-enter the window proc.
      unsafe {
        match msg {
          WM_ACTIVATE | WM_SHOWWINDOW => (&*(data as *const F))(),
          WM_SIZE if wparam.0 == SIZE_MINIMIZED as usize => (&*(data as *const F))(),
          WM_NCDESTROY => {
            let _ = RemoveWindowSubclass(hwnd, Some(observe::<F>), id);
            drop(Box::from_raw(data as *mut F));
          }
          _ => {}
        }
        DefSubclassProc(hwnd, msg, wparam, lparam)
      }
    }

    let callback = Box::into_raw(Box::new(notify));
    // SAFETY: This runs once on the HWND's owning thread before attaching CEF.
    if !unsafe { SetWindowSubclass(self.hwnd(), Some(observe::<F>), 1, callback as usize) }
      .as_bool()
    {
      unsafe { drop(Box::from_raw(callback)) };
      return Err(tauri_runtime::Error::CreateWindow(
        "failed to observe Win32 host activation".into(),
      ));
    }
    Ok(())
  }

  pub(crate) fn cef_host_handle(&self) -> cef::sys::cef_window_handle_t {
    cef::sys::HWND(self.hwnd().0 as *mut _)
  }

  pub(crate) fn hwnd(&self) -> HWND {
    let handle = self
      .window
      .window_handle()
      .expect("failed to get window handle");
    match handle.as_raw() {
      RawWindowHandle::Win32(handle) => HWND(handle.hwnd.get() as _),
      other => panic!("expected Win32 window handle, got {other:?}"),
    }
  }

  pub(crate) fn is_enabled(&self) -> bool {
    unsafe { IsWindowEnabled(self.hwnd()) }.as_bool()
  }

  pub(crate) fn set_enabled(&self, enabled: bool) {
    let _ = unsafe { EnableWindow(self.hwnd(), enabled) };
  }

  pub(crate) fn set_overlay_icon(&self, icon: Option<Icon<'static>>) {
    let Ok(taskbar) =
      (unsafe { CoCreateInstance::<_, ITaskbarList3>(&TaskbarList, None, CLSCTX_SERVER) })
    else {
      return;
    };

    let icon = icon.and_then(icon_to_hicon);
    let hwnd = self.hwnd();

    if let Some(icon) = icon {
      let _ = unsafe { taskbar.SetOverlayIcon(hwnd, icon, None) };
      let _ = unsafe { DestroyIcon(icon) };
    } else {
      let _ = unsafe { taskbar.SetOverlayIcon(hwnd, Default::default(), None) };
    }
  }

  pub(crate) fn set_progress_bar(&self, state: ProgressBarState) {
    let Ok(taskbar) =
      (unsafe { CoCreateInstance::<_, ITaskbarList3>(&TaskbarList, None, CLSCTX_SERVER) })
    else {
      return;
    };

    let hwnd = self.hwnd();
    if let Some(status) = state.status {
      let flag = match status {
        ProgressBarStatus::None => TBPF_NOPROGRESS,
        ProgressBarStatus::Normal => TBPF_NORMAL,
        ProgressBarStatus::Indeterminate => TBPF_INDETERMINATE,
        ProgressBarStatus::Paused => TBPF_PAUSED,
        ProgressBarStatus::Error => TBPF_ERROR,
      };
      let _ = unsafe { taskbar.SetProgressState(hwnd, flag) };
    }

    if let Some(progress) = state.progress {
      let _ = unsafe { taskbar.SetProgressValue(hwnd, progress.min(100), 100) };
    }
  }

  pub(crate) fn set_background_color(&mut self, _color: Option<Color>) {
    // Nothing to do here, the background color is already updated in the window attributes,
    // and the background surface will be drawn in the next frame.
    // Just request a redraw.
    self.window.request_redraw();
  }

  /// Paints the window's own background over everything its webviews do not
  /// cover — the window is `WS_CLIPCHILDREN`, so live webviews clip themselves
  /// out of this paint.
  ///
  /// This is the only thing that ever paints the window itself: winit registers
  /// its window class without a background brush, and Windows leaves the pixels
  /// a destroyed child window drew last sitting in the parent's client area. A
  /// closed webview would otherwise keep showing its final frame — visible, and
  /// backed by no window at all — for as long as the window lived. Destroying
  /// the webview's window invalidates the area it covered, so painting on every
  /// redraw is what clears it.
  pub(crate) fn draw_background_surface(&mut self) {
    if self.children.iter().any(|child| child.offscreen.is_some()) {
      return;
    }
    let size = self.window.surface_size();
    let (Some(width), Some(height)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
    else {
      return;
    };

    if self.background_surface.is_none() {
      let Some(handle) = SoftbufferWindowHandle::new(self.window.as_ref()) else {
        return;
      };
      let Ok(context) = softbuffer::Context::new(handle) else {
        return;
      };
      let Ok(surface) = softbuffer::Surface::new(&context, handle) else {
        return;
      };
      self.background_surface = Some(surface);
    }

    let Some(surface) = &mut self.background_surface else {
      return;
    };

    let color = match self.attrs.background_color {
      Some(Color(r, g, b, _)) => (b as u32) | ((g as u32) << 8) | ((r as u32) << 16),
      // A transparent window paints nothing so the desktop shows through, while
      // an ordinary one falls back to the opaque white a blank browser shows.
      None if self.attrs.inner.transparent => 0,
      None => 0x00ff_ffff,
    };

    if surface.resize(width, height).is_ok()
      && let Ok(mut buffer) = surface.buffer_mut()
    {
      buffer.fill(color);
      let _ = buffer.present();
    }
  }

  /// The visible frame height reported by DWM (`DWMWA_EXTENDED_FRAME_BOUNDS`).
  ///
  /// winit's `outer_size` includes the invisible resize/shadow border, which
  /// throws off vertical centering for decorated windows. The DWM extended
  /// frame bounds describe the actually-visible window rectangle, so its height
  /// is what should be used when centering. Returns `None` on failure.
  pub(crate) fn dwm_visible_frame_height(&self) -> Option<u32> {
    let mut rect = RECT::default();
    let result = unsafe {
      DwmGetWindowAttribute(
        self.hwnd(),
        DWMWA_EXTENDED_FRAME_BOUNDS,
        &mut rect as *mut _ as *mut _,
        std::mem::size_of::<RECT>() as u32,
      )
    };
    result.ok()?;
    Some((rect.bottom - rect.top) as u32)
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use windows::{
    Win32::UI::{
      Input::KeyboardAndMouse::{GetFocus, SetFocus},
      WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, SW_HIDE, SW_SHOWNOACTIVATE, ShowWindow, WS_CHILD, WS_POPUP,
        WS_VISIBLE,
      },
    },
    core::w,
  };

  #[test]
  fn child_keyboard_focus_preserves_host_focus_until_hidden() {
    // Use the system STATIC class so this exercises actual HWND focus without starting CEF.
    let create = |style, parent| unsafe {
      CreateWindowExW(
        Default::default(),
        w!("STATIC"),
        w!(""),
        style,
        -100,
        -100,
        1,
        1,
        parent,
        None,
        None,
        None,
      )
      .expect("create test HWND")
    };
    let host = create(WS_POPUP, None);
    let child = create(WS_CHILD | WS_VISIBLE, Some(host));
    // SAFETY: Both HWNDs live on this test thread. Destroying the parent destroys the child.
    unsafe {
      let _ = ShowWindow(host, SW_SHOWNOACTIVATE);
      // SetFocus returns the previous focus, which may be null on a fresh thread.
      let _ = SetFocus(Some(host));
      assert_eq!(GetFocus(), host);
      assert!(is_active_host(host));
      SetFocus(Some(child)).expect("transfer focus to the child");
      assert_eq!(GetFocus(), child);
      assert!(is_active_host(host));
      let _ = ShowWindow(host, SW_HIDE);
      assert!(!is_active_host(host));
      DestroyWindow(host).expect("destroy test HWNDs");
    }
  }
}
