//! SQLite's command-line shell (`sqlite3`), its `main` as a function.

use std::ffi::{CString, c_char, c_int};

unsafe extern "C" {
	fn sqlite3_shell_main(argc: c_int, argv: *mut *mut c_char) -> c_int;
	#[cfg(windows)]
	fn _setmode(fd: c_int, mode: c_int) -> c_int;
}

/// Runs the shell with `args` (without its name) on this process's standard
/// streams; its status. It may end the process itself, and leaves its state
/// behind: a process runs it once, and nothing else.
#[must_use]
pub fn run(args: impl IntoIterator<Item = String>) -> i32 {
	// Its `wmain`, which is not compiled, does so too: lines end with `\n`.
	#[cfg(windows)]
	// SAFETY: fd 1 is the C runtime's standard output; 0x8000 is `_O_BINARY`.
	unsafe {
		_setmode(1, 0x8000);
	}
	// An argument cannot hold a NUL: the system ended it there.
	let mut argv: Vec<*mut c_char> = std::iter::once("sqlite3".to_owned())
		.chain(args)
		.map(|arg| CString::new(arg).unwrap_or_default().into_raw())
		.collect();
	let argc = c_int::try_from(argv.len()).unwrap_or(c_int::MAX);
	argv.push(std::ptr::null_mut());
	// SAFETY: `argv` holds `argc` strings and a null, as `main` is given,
	// which live to the end of the process.
	unsafe { sqlite3_shell_main(argc, argv.as_mut_ptr()) }
}
