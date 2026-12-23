//! FIFOs on Windows, between commands of one shell and between processes.

#![cfg(windows)]

use std::process::{Command, Stdio};

const BASH: &str = env!("CARGO_BIN_EXE_bash");

/// Runs `script` in an empty folder with a FIFO `ff`; what it prints. A
/// script that hangs is ended after 20 seconds.
fn run(script: &str) -> String {
	let dir = tempfile::tempdir().unwrap();
	let out = Command::new(BASH)
		.args(["-c", &format!("mkfifo ff && timeout 20 \"$BASH\" -c \"$1\" 2>&1"), "sh", script])
		.current_dir(dir.path())
		.stdin(Stdio::null())
		.output()
		.unwrap();
	String::from_utf8(out.stdout).unwrap()
}

#[test]
fn tools_tell_a_fifo_from_a_file() {
	let script = "[ -p ff ] && [ ! -f ff ] && echo p; ls -l ff | cut -c1; ls -F; find . -type p; \
	              stat -c %F ff; ln -s ff l; [ -p l ] && echo link; mkfifo ff; rm ff l; ls";
	assert_eq!(
		run(script),
		"p\np\nff|\n./ff\nfifo\nlink\nmkfifo: cannot create fifo 'ff': File exists\n"
	);
}

#[test]
fn each_end_waits_for_the_other() {
	assert_eq!(run("echo hi > ff & sleep 0.2; cat ff"), "hi\n");
	assert_eq!(run("{ sleep 0.2; echo hi > ff; } & cat < ff"), "hi\n");
	assert_eq!(run("timeout 0.3 cat ff; echo $?"), "124\n");
	assert_eq!(run("cat < ff & sleep 0.2; kill $!; wait $!; echo $?"), "143\n");
}

#[test]
fn an_external_program_has_either_end() {
	assert_eq!(run("seq 3 > ff & cmd //c findstr 2 < ff | tr -d '\\r'"), "2\n");
	assert_eq!(run("cmd //c echo hi > ff & cat ff | tr -d '\\r'"), "hi\n");
}

#[test]
fn nothing_is_lost_between_processes() {
	let script = "head -c 20000000 /dev/urandom > in; { \"$BASH\" -c 'cat in > ff' & }; cat ff | \
	              cmp - in && echo same";
	assert_eq!(run(script), "same\n");
}

#[test]
fn lines_of_many_writers_stay_whole() {
	let script = "{ for i in 1 2 3 4 5 6; do \"$BASH\" -c \"for j in {1..200}; do echo \
	              $i-\\$j-xxxxxxxx; done > ff\" & done; wait; } 9> ff & cat ff | sort -u | grep \
	              -cxE '[1-6]-[0-9]+-x{8}'";
	assert_eq!(run(script), "1200\n");
}

#[test]
fn one_descriptor_reads_what_it_writes() {
	let script = "exec 3<>ff; rm ff; echo one >&3; echo two >&3; read -u3 a; read -u3 b; echo $a \
	              $b; read -t 0.1 -u3 c || echo none";
	assert_eq!(run(script), "one two\nnone\n");
}

#[test]
fn an_open_reader_has_later_writers_too() {
	let script = "echo first > ff & exec 3<ff; cat <&3; echo end; echo late > ff; cat <&3; read \
	              -u3 x; echo $?";
	assert_eq!(run(script), "first\nend\nlate\n1\n");
	// A writer after the reader closed waits for the next one.
	assert_eq!(
		run("for i in 1 2 3 4 5; do echo $i > ff; done & for i in 1 2 3 4 5; do cat ff; done"),
		"1\n2\n3\n4\n5\n"
	);
}

#[test]
fn a_second_reader_is_refused() {
	assert_eq!(
		run("exec 3<>ff; cat ff; echo $?"),
		"cat: ff: another process is reading this FIFO\n1\n"
	);
}
