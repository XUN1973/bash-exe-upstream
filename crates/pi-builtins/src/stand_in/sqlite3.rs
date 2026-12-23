//! `sqlite3`: SQLite's own shell, which `bash.exe` runs in a process of its
//! own ([`RUN_SQLITE3`]), as its state and its `exit` calls are the
//! process's.

use std::{
	ffi::OsString,
	path::{Path, PathBuf},
	sync::OnceLock,
};

use crate::host::{Host, ShellCommand, Utility, strip_errno};

/// The option that makes the program be `sqlite3` with the arguments after it.
pub const RUN_SQLITE3: &str = "--pi-sqlite3";

static PROGRAM: OnceLock<PathBuf> = OnceLock::new();

/// Offers `sqlite3`, which is `program` started with [`RUN_SQLITE3`]: called
/// first thing in the `main` of a program that has SQLite's shell. Without it
/// there is no such command.
pub fn use_sqlite3(program: &Path) {
	let _ = PROGRAM.set(program.to_path_buf());
}

/// Whether [`use_sqlite3`] was called.
pub(crate) fn is_offered() -> bool {
	PROGRAM.get().is_some()
}

/// The arguments, as given.
#[derive(clap::Parser)]
#[command(disable_help_flag = true, disable_version_flag = true)]
pub(crate) struct Sqlite3 {
	#[arg(num_args = 0..)]
	argv: Vec<OsString>,
}

impl Utility for Sqlite3 {
	const NAME: &'static str = "sqlite3";
	const RUNS_COMMANDS: bool = true;

	/// Past a `--`, clap takes every argument as it is.
	fn rewrite_argv(mut argv: Vec<OsString>) -> Result<Vec<OsString>, String> {
		argv.insert(argv.len().min(1), "--".into());
		Ok(argv)
	}

	fn run(self, host: &mut Host) -> i32 {
		let program = PROGRAM.get().map(|program| program.clone().into_os_string());
		let mut argv = Vec::from_iter(program);
		argv.push(RUN_SQLITE3.into());
		argv.extend(self.argv);
		let mut command = ShellCommand::new(argv);
		if let Ok(stdin) = host.stdin.file().to_fd() {
			command = command.stdin(stdin);
		}
		match host.run_command(command) {
			Ok(status) => status.code(),
			Err(_) if host.is_cancelled() => 130,
			Err(error) => {
				host.error(strip_errno(&error), 126);
				126
			},
		}
	}
}
