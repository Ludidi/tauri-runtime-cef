// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Chrome style does not call CefDragHandler::OnDragEnter. Observe file paths
//! at the browser HWND and leave hit testing, drop effects and DOM events to
//! Chromium. The existing drag bridge remains the only Tauri event producer.

use std::{
  ffi::OsString,
  os::windows::ffi::OsStringExt,
  path::PathBuf,
  sync::{Arc, Mutex},
};

use windows::{
  Win32::{
    Foundation::{E_UNEXPECTED, HWND, POINTL},
    System::{
      Com::{CoTaskMemFree, IDataObject},
      Ole::{DROPEFFECT, IDropTarget, IDropTarget_Impl, RegisterDragDrop, RevokeDragDrop},
      SystemServices::MODIFIERKEYS_FLAGS,
      Threading::GetCurrentThreadId,
    },
    UI::{
      Shell::{IShellItemArray, SHCreateShellItemArrayFromDataObject, SIGDN_FILESYSPATH},
      WindowsAndMessaging::{GetPropW, GetWindowThreadProcessId},
    },
  },
  core::{Error, Interface, Ref, Result, implement, w},
};

use super::DragDropState;

pub(crate) fn install_chrome_drop_target(
  hwnd: HWND,
  state: Arc<Mutex<DragDropState>>,
) -> Result<()> {
  // Only inspect the HWND returned synchronously by the new browser on its
  // owning STA. Never enumerate descendants or borrow another process's COM object.
  unsafe {
    if GetWindowThreadProcessId(hwnd, None) != GetCurrentThreadId() {
      return Err(Error::new(E_UNEXPECTED, "CEF drop target belongs to another thread"));
    }
    // Windows OLE keeps the registered IDropTarget in this private property.
    // Take a strong reference before revoking the registration. Chromium will
    // revoke the replacement at HWND teardown, releasing both objects.
    let raw = GetPropW(hwnd, w!("OleDropTargetInterface")).0;
    let original = IDropTarget::from_raw_borrowed(&raw)
      .ok_or_else(|| Error::new(E_UNEXPECTED, "No OLE drop target on the CEF window"))?
      .clone();
    let target: IDropTarget = ChromeDropTarget { original: original.clone(), state }.into();
    RevokeDragDrop(hwnd)?;
    if let Err(error) = RegisterDragDrop(hwnd, &target) {
      RegisterDragDrop(hwnd, &original)?;
      return Err(error);
    }
  }
  Ok(())
}

fn file_paths(data: &IDataObject) -> Option<Vec<PathBuf>> {
  // Shell items preserve Unicode and long paths. Virtual items and URL drags
  // have no file-system path and are handled by Chromium alone.
  unsafe {
    let items: IShellItemArray = SHCreateShellItemArrayFromDataObject(data).ok()?;
    let paths: Vec<_> = (0..items.GetCount().ok()?)
      .filter_map(|index| {
        let item = items.GetItemAt(index).ok()?;
        let name = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let path = PathBuf::from(OsString::from_wide(name.as_wide()));
        CoTaskMemFree(Some(name.0.cast()));
        path.is_absolute().then_some(path)
      })
      .collect();
    (!paths.is_empty()).then_some(paths)
  }
}

#[implement(IDropTarget)]
struct ChromeDropTarget {
  original: IDropTarget,
  state: Arc<Mutex<DragDropState>>,
}

#[allow(non_snake_case)]
impl IDropTarget_Impl for ChromeDropTarget_Impl {
  fn DragEnter(
    &self,
    data: Ref<'_, IDataObject>,
    keys: MODIFIERKEYS_FLAGS,
    point: &POINTL,
    effect: *mut DROPEFFECT,
  ) -> Result<()> {
    let paths = data.as_ref().and_then(file_paths);
    // Never hold the state lock across a call into Chromium or a drag source.
    *self.state.lock().unwrap() = DragDropState {
      native_entered: paths.is_some(),
      paths,
      entered: false,
    };
    let result = unsafe { self.original.DragEnter(data.as_ref(), keys, *point, effect) };
    if result.is_err() {
      *self.state.lock().unwrap() = DragDropState::default();
    }
    result
  }

  fn DragOver(
    &self,
    keys: MODIFIERKEYS_FLAGS,
    point: &POINTL,
    effect: *mut DROPEFFECT,
  ) -> Result<()> {
    unsafe { self.original.DragOver(keys, *point, effect) }
  }

  fn DragLeave(&self) -> Result<()> {
    // Invalidate paths immediately, even when the renderer never sends leave.
    // Keep the entered flag so the pending DOM leave can close the UI state.
    self.state.lock().unwrap().paths = None;
    unsafe { self.original.DragLeave() }
  }

  fn Drop(
    &self,
    data: Ref<'_, IDataObject>,
    keys: MODIFIERKEYS_FLAGS,
    point: &POINTL,
    effect: *mut DROPEFFECT,
  ) -> Result<()> {
    let result = unsafe { self.original.Drop(data.as_ref(), keys, *point, effect) };
    if result.is_err() {
      self.state.lock().unwrap().paths = None;
    }
    result
  }
}
