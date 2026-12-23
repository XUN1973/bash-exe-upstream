//! `sqlite3`: SQLite's own shell, which `bash.exe` runs in a process of its
//! own ([`RUN_SQLITE3`]), as its state and its `exit` calls are the
//! process's.

use std::ffi::OsString;

use crate::host::{Host, ShellCommand, Utility, strip_errno};

/// The option that makes the program be `sqlite3` with the arguments after it.
pub const RUN_SQLITE3: &str = "--pi-sqlite3";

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
		let status = std::env::current_exe().and_then(|program| {
			let mut argv = vec![program.into_os_string(), RUN_SQLITE3.into()];
			argv.extend(self.argv);
			let mut command = ShellCommand::new(argv);
			if let Ok(stdin) = host.stdin.file().to_fd() {
				command = command.stdin(stdin);
			}
			host.run_command(command)
		});
		match status {
			Ok(status) => status.code(),
			Err(_) if host.is_cancelled() => 130,
			Err(error) => {
				host.error(strip_errno(&error), 126);
				126
			},
		}
	}
}
