// Copyright 2019-2024 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

//! The entry points CEF's Windows bootstrap executables call.
//!
//! See the [`sandbox`](crate::sandbox) module docs for why an application has to be hosted
//! by one to be sandboxed on Windows.

/// Exports an application's entry function to CEF's Windows bootstrap executables, so the
/// application can run sandboxed on Windows.
///
/// CEF's `bootstrap.exe` (for a windowed application) and `bootstrapc.exe` (for a console
/// one) load the DLL named after themselves and call the `RunWinMain` or `RunConsoleMain`
/// it exports, passing the sandbox information only they can create. This exports both:
/// each records that pointer for the runtime and then calls the entry function, which is
/// the same one the application's own executable calls. On other platforms it expands to
/// nothing.
///
/// The entry function takes no arguments and returns `()` or a `Result<(), E>`, and has to
/// carry [`cef_entry_point`](crate::cef_entry_point), because the child processes are the
/// same host and the same DLL.
///
/// ```ignore
/// // src/lib.rs, in a crate that also builds a `cdylib`
/// #[tauri_runtime_cef::cef_entry_point]
/// pub fn run() {
///   tauri::Builder::<tauri_runtime_cef::CefRuntime>::new()
///     .run(tauri::generate_context!())
///     .expect("error while running tauri application");
/// }
///
/// tauri_runtime_cef::windows_bootstrap_entry!(run);
/// ```
///
/// To ship it, put the DLL next to a copy of the bootstrap executable from the CEF
/// distribution, both named after the application: `app.exe` and `app.dll`.
#[macro_export]
macro_rules! windows_bootstrap_entry {
  ($entry:path) => {
    #[cfg(windows)]
    const _: () = {
      /// Called by CEF's `bootstrap.exe`.
      #[unsafe(no_mangle)]
      unsafe extern "C" fn RunWinMain(
        _instance: *mut ::std::ffi::c_void,
        _command_line: *mut u16,
        _command_show: ::std::ffi::c_int,
        sandbox_info: *mut ::std::ffi::c_void,
        _version_info: *mut ::std::ffi::c_void,
      ) -> ::std::ffi::c_int {
        // SAFETY: the pointer is the one the bootstrap executable passed, and nothing has
        // started CEF yet.
        unsafe { $crate::set_windows_sandbox_info(sandbox_info) };
        $crate::__bootstrap::ExitCode::exit_code($entry())
      }

      /// Called by CEF's `bootstrapc.exe`.
      #[unsafe(no_mangle)]
      unsafe extern "C" fn RunConsoleMain(
        _argc: ::std::ffi::c_int,
        _argv: *mut *mut ::std::ffi::c_char,
        sandbox_info: *mut ::std::ffi::c_void,
        _version_info: *mut ::std::ffi::c_void,
      ) -> ::std::ffi::c_int {
        // SAFETY: as in `RunWinMain`.
        unsafe { $crate::set_windows_sandbox_info(sandbox_info) };
        $crate::__bootstrap::ExitCode::exit_code($entry())
      }
    };
  };
}

/// What an entry function's return value means as a process exit code.
pub trait ExitCode {
  /// The exit code the bootstrap executable returns.
  fn exit_code(self) -> std::ffi::c_int;
}

impl ExitCode for () {
  fn exit_code(self) -> std::ffi::c_int {
    0
  }
}

impl<E: std::fmt::Debug> ExitCode for Result<(), E> {
  /// As `fn main() -> Result<(), E>` does: the error goes to standard error and the
  /// process fails.
  fn exit_code(self) -> std::ffi::c_int {
    match self {
      Ok(()) => 0,
      Err(error) => {
        eprintln!("Error: {error:?}");
        1
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use super::ExitCode;

  #[test]
  fn an_entry_function_that_returns_reports_success() {
    assert_eq!(().exit_code(), 0);
    assert_eq!(Ok::<(), String>(()).exit_code(), 0);
  }

  #[test]
  fn an_entry_function_that_fails_reports_failure() {
    assert_eq!(Err::<(), _>("no display").exit_code(), 1);
  }
}
