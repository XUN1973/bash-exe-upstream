//! Compiles SQLite's amalgamation (`sqlite-amalgamation-3550000.zip`, files
//! unchanged) with what the official `sqlite3` program has in it.

fn main() {
	println!("cargo:rerun-if-changed=src");
	let mut build = cc::Build::new();
	for option in [
		"SQLITE_THREADSAFE=0",
		"SQLITE_ENABLE_BYTECODE_VTAB",
		"SQLITE_ENABLE_DBPAGE_VTAB",
		"SQLITE_ENABLE_DBSTAT_VTAB",
		"SQLITE_ENABLE_EXPLAIN_COMMENTS",
		"SQLITE_ENABLE_FTS4",
		"SQLITE_ENABLE_FTS5",
		"SQLITE_ENABLE_GEOPOLY",
		"SQLITE_ENABLE_MATH_FUNCTIONS",
		"SQLITE_ENABLE_OFFSET_SQL_FUNC",
		"SQLITE_ENABLE_PERCENTILE",
		"SQLITE_ENABLE_RTREE",
		"SQLITE_ENABLE_STMTVTAB",
		"SQLITE_ENABLE_UNKNOWN_SQL_FUNCTION",
	] {
		let (name, value) = option.split_once('=').unwrap_or((option, "1"));
		build.define(name, value);
	}
	build
		.define("main", "sqlite3_shell_main")
		.files(["src/shell.c", "src/sqlite3.c"])
		.opt_level(2)
		.warnings(false)
		.compile("sqlite3_shell");
}
