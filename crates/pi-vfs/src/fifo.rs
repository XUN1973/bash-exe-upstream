//! FIFOs on Windows, which has none in its file system.
//!
//! The file is an empty reparse point with the tag WSL gives its FIFOs
//! ([`create`]): a program that does not know it fails to open it, instead of
//! reading an empty file. The data takes a named pipe, named after the file's
//! identity, so a renamed FIFO stays the same one:
//!
//! - The process opening the FIFO to read creates the pipe and runs a [`Relay`]
//!   thread, which takes any number of writers and passes on what they write
//!   through a second pipe, whose other end is what the open returns. Once
//!   every writer has closed, that pipe ends too. A reader of an asynchronous
//!   end asks [`Writers`] instead, and has the input of later ones.
//! - A writer opens the pipe by its name, trying again until there is a reader.
//!   It is taken once the relay has sent it a byte: a relay about to end takes
//!   nobody, and the writer goes on waiting for the next reader.
//!
//! Every write is one message of the first pipe, passed on whole before
//! another writer's. One process reads at a time; a second open to read fails.

use std::{
	collections::VecDeque,
	fs::File,
	io::{self, Read},
	os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
	path::Path,
	ptr,
	sync::{
		Arc, LazyLock,
		atomic::{AtomicU32, Ordering},
		mpsc,
	},
	task::Waker,
	thread,
	time::{Duration, Instant},
};

use parking_lot::Mutex;
use windows_sys::Win32::{
	Foundation::{
		CloseHandle, ERROR_ACCESS_DENIED, ERROR_CANT_ACCESS_FILE, ERROR_FILE_NOT_FOUND,
		ERROR_IO_PENDING, ERROR_MORE_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, GENERIC_READ,
		GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
	},
	Security::{GetTokenInformation, TOKEN_QUERY, TokenIsAppContainer},
	Storage::FileSystem::{
		CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_WRITE_ATTRIBUTES,
		OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
	},
	System::{
		IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
		Pipes::{
			ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_READMODE_MESSAGE,
			PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_TYPE_MESSAGE, PIPE_UNLIMITED_INSTANCES,
			PeekNamedPipe,
		},
		Threading::{
			CreateEventW, GetCurrentProcess, INFINITE, OpenProcessToken, SetEvent,
			WaitForMultipleObjects, WaitForSingleObject,
		},
	},
};

use crate::{error::cancelled, native::find_fifo};

/// Pipe buffer size, and the most one read takes.
const BUF: usize = 64 << 10;

/// How often an open that waits looks for its other end and at its
/// cancellation.
const POLL: Duration = Duration::from_millis(5);

/// How long an open to read waits for another reader, which may be closing.
const HANDOVER: Duration = Duration::from_secs(1);

/// The most writers at once: a thread waits for 64 objects at most, and two
/// are the relay's own. Further ones wait to open.
const MAX_WRITERS: usize = 62;

/// Where this process may create named pipes: `\\.\pipe\LOCAL\` inside an
/// `AppContainer`, which may create them nowhere else (any other name fails
/// with access denied, so every spawn would), else `\\.\pipe\`. Not
/// `LOCAL\` everywhere: outside an `AppContainer` it is a plain name with a
/// backslash, and programs that probe the path first, like `cmd`'s
/// `type`, report it not found.
pub static PIPE_PREFIX: LazyLock<&'static str> = LazyLock::new(|| {
	let mut token: HANDLE = ptr::null_mut();
	// SAFETY: the pseudo handle needs no closing; `token` is written on
	// success.
	if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token) } == 0 {
		return r"\\.\pipe\";
	}
	let mut is_app_container = 0u32;
	let mut len = 0u32;
	// SAFETY: a valid token and a u32 buffer of the size we pass.
	let ok = unsafe {
		GetTokenInformation(
			token,
			TokenIsAppContainer,
			(&raw mut is_app_container).cast(),
			size_of::<u32>() as u32,
			&raw mut len,
		)
	};
	// SAFETY: `token` is ours and still open.
	unsafe { CloseHandle(token) };
	if ok != 0 && is_app_container != 0 {
		r"\\.\pipe\LOCAL\"
	} else {
		r"\\.\pipe\"
	}
});

/// What [`open`] opened: the end to read, the end to write, or both.
#[derive(Debug, Default)]
pub struct Ends {
	pub read:    Option<File>,
	pub write:   Option<File>,
	/// Of an `overlapped` end to read, which does not end with them.
	pub writers: Option<Arc<Writers>>,
}

/// How many writers a FIFO has open, for its reader: without any, and with
/// nothing left to read, a read is at the end of input for now.
#[derive(Debug, Default)]
pub struct Writers(Mutex<(usize, Option<Waker>)>);

impl Writers {
	/// Whether there is none; else `waker` is woken once there is none.
	pub fn is_none_left(&self, waker: &Waker) -> bool {
		let mut state = self.0.lock();
		if state.0 > 0 {
			state.1 = Some(waker.clone());
		}
		state.0 == 0
	}

	fn set(&self, count: usize) {
		let mut state = self.0.lock();
		state.0 = count;
		let waker = if count == 0 { state.1.take() } else { None };
		drop(state);
		if let Some(waker) = waker {
			waker.wake();
		}
	}
}

/// Whether `error`, of opening a file, is what a FIFO's own file gives.
pub fn may_be_fifo(error: &io::Error) -> bool {
	is_os(error, ERROR_CANT_ACCESS_FILE)
}

/// Opens the FIFO `path` names, `None` when it names none, waiting for the
/// other end until `is_cancelled`; with `read` and `write` both there is
/// nothing to wait for. `overlapped` ends are for asynchronous I/O.
pub fn open(
	path: &Path,
	read: bool,
	write: bool,
	overlapped: bool,
	is_cancelled: &dyn Fn() -> bool,
) -> io::Result<Option<Ends>> {
	let Some((volume, index)) = find_fifo(path) else {
		return Ok(None);
	};
	let name = wide(&format!("{}obash-fifo-{volume:x}-{index:x}", *PIPE_PREFIX));
	let mut ends = Ends::default();
	if read {
		ends.writers = overlapped.then(Arc::default);
		let (file, connected) = open_reader(&name, ends.writers.clone(), is_cancelled)?;
		if !write {
			wait_for_writer(&connected, is_cancelled)?;
		}
		ends.read = Some(file);
	}
	if write {
		ends.write = Some(open_writer(&name, overlapped, is_cancelled)?);
	}
	Ok(Some(ends))
}

fn wait_for_writer(
	connected: &mpsc::Receiver<()>,
	is_cancelled: &dyn Fn() -> bool,
) -> io::Result<()> {
	loop {
		match connected.recv_timeout(POLL) {
			Ok(()) => return Ok(()),
			Err(mpsc::RecvTimeoutError::Timeout) if is_cancelled() => return Err(cancelled()),
			Err(mpsc::RecvTimeoutError::Timeout) => {},
			Err(mpsc::RecvTimeoutError::Disconnected) => {
				return Err(io::Error::other("the FIFO's relay ended"));
			},
		}
	}
}

/// The reader's end, and what tells that the first writer came.
fn open_reader(
	name: &[u16],
	count: Option<Arc<Writers>>,
	is_cancelled: &dyn Fn() -> bool,
) -> io::Result<(File, mpsc::Receiver<()>)> {
	static SEQ: AtomicU32 = AtomicU32::new(0);
	let since = Instant::now();
	let first = loop {
		match listen(name, true) {
			Ok(pipe) => break pipe,
			Err(error) if !is_os(&error, ERROR_ACCESS_DENIED) => return Err(error),
			Err(_) if is_cancelled() => return Err(cancelled()),
			Err(_) if since.elapsed() >= HANDOVER => {
				return Err(io::Error::new(
					io::ErrorKind::ResourceBusy,
					"another process is reading this FIFO",
				));
			},
			Err(_) => thread::sleep(POLL),
		}
	};
	let own = wide(&format!(
		"{}obash-fifo-out-{}-{}",
		*PIPE_PREFIX,
		std::process::id(),
		SEQ.fetch_add(1, Ordering::Relaxed)
	));
	let out = server(&own, PIPE_TYPE_BYTE | PIPE_READMODE_BYTE, true, 1)?;
	let file = client(&own, GENERIC_READ | FILE_WRITE_ATTRIBUTES, count.is_some())?;
	let (sender, connected) = mpsc::channel();
	let relay = Relay::new(name.to_vec(), first, out, count)?;
	thread::Builder::new()
		.name("fifo-relay".to_owned())
		.stack_size(128 << 10)
		.spawn(move || {
			// Its end, for whatever reason, is the reader's end of input.
			let _ = relay.run(&sender);
		})?;
	Ok((file, connected))
}

/// A writer's end, once a relay took it.
fn open_writer(
	name: &[u16],
	overlapped: bool,
	is_cancelled: &dyn Fn() -> bool,
) -> io::Result<File> {
	loop {
		match client(name, GENERIC_READ | GENERIC_WRITE, overlapped) {
			Ok(file) => {
				// Taken by a byte to read; an error is a relay that ended.
				while let Some(available) = available(&file) {
					if available > 0 {
						(&file).read_exact(&mut [0])?;
						return Ok(file);
					}
					if is_cancelled() {
						return Err(cancelled());
					}
					thread::sleep(Duration::from_millis(1));
				}
			},
			Err(error) if is_os(&error, ERROR_FILE_NOT_FOUND) || is_os(&error, ERROR_PIPE_BUSY) => {},
			Err(error) => return Err(error),
		}
		if is_cancelled() {
			return Err(cancelled());
		}
		thread::sleep(POLL);
	}
}

/// Bytes to read from the pipe `file`; `None` once its other end is closed,
/// and for what is no pipe.
fn available(file: &File) -> Option<u32> {
	let mut available = 0;
	// SAFETY: an open handle; only the count is asked for.
	let ok = unsafe {
		PeekNamedPipe(
			file.as_raw_handle(),
			ptr::null_mut(),
			0,
			ptr::null_mut(),
			&raw mut available,
			ptr::null_mut(),
		)
	};
	(ok != 0).then_some(available)
}

/// Waits until a read of `file` does not block, when it is a pipe, failing
/// with [`crate::cancelled`] once `is_cancelled`.
pub(crate) fn wait_readable(file: &File, is_cancelled: impl Fn() -> bool) -> io::Result<()> {
	while available(file) == Some(0) {
		if is_cancelled() {
			return Err(cancelled());
		}
		thread::sleep(Duration::from_millis(1));
	}
	Ok(())
}

/// The thread between a FIFO's writers and its reader.
struct Relay {
	name:     Vec<u16>,
	/// The pipe the reader has the other end of.
	out:      Io,
	/// A read of `out` that never gets anything: it ends when the reader
	/// closes.
	gone:     Io,
	writers:  VecDeque<Io>,
	/// The instance the next writer opens; none while there are
	/// [`MAX_WRITERS`].
	listener: Option<Io>,
	/// Whether a writer has come yet.
	came:     bool,
	/// Told how many writers there are; without it the relay ends with them.
	count:    Option<Arc<Writers>>,
}

impl Relay {
	fn new(
		name: Vec<u16>,
		first: OwnedHandle,
		out: OwnedHandle,
		count: Option<Arc<Writers>>,
	) -> io::Result<Self> {
		Ok(Self {
			name,
			gone: Io::new(out.try_clone()?, 1)?,
			out: Io::new(out, 0)?,
			writers: VecDeque::new(),
			listener: Some(Io::new(first, BUF)?),
			came: false,
			count,
		})
	}

	/// Until the reader closes, or the last writer has if nobody is told.
	fn run(mut self, connected: &mpsc::Sender<()>) -> io::Result<()> {
		// Started by the thread they are for: what one that ends has in flight
		// is cancelled.
		self.gone.read();
		if let Some(listener) = &mut self.listener {
			listener.connect();
		}
		loop {
			self.wait();
			if self.gone.is_done() {
				return Ok(());
			}
			// In the order they came: what one wrote before it closed goes
			// ahead of what the next one, opened after that, writes.
			for _ in 0..self.writers.len() {
				if let Some(mut writer) = self.writers.pop_front()
					&& writer.pass_on(&mut self.out)?
				{
					self.writers.push_back(writer);
				}
			}
			self.accept(connected)?;
			let another = self.listener.as_ref().is_some_and(Io::is_done);
			if self.came && self.writers.is_empty() && !another {
				let Some(count) = &self.count else {
					return Ok(());
				};
				count.set(0);
			}
		}
	}

	fn wait(&self) {
		let events: Vec<HANDLE> = std::iter::once(&self.gone)
			.chain(&self.writers)
			.chain(&self.listener)
			.map(|io| io.event.as_raw_handle())
			.collect();
		// SAFETY: open events, at most 64 of them.
		unsafe { WaitForMultipleObjects(events.len() as u32, events.as_ptr(), 0, INFINITE) };
	}

	/// Takes the writer that opened the listening instance, if one did.
	fn accept(&mut self, connected: &mpsc::Sender<()>) -> io::Result<()> {
		if let Some(mut writer) = self.listener.take_if(|listener| listener.is_done()) {
			// One that is gone already has given up its open.
			if let Some(count) = &self.count {
				count.set(self.writers.len() + 1);
			}
			if writer.finish().is_ok() && writer.write(&[0]).is_ok() {
				writer.read();
				self.writers.push_back(writer);
				self.came = true;
				let _ = connected.send(());
			}
		}
		if self.listener.is_none() && self.writers.len() < MAX_WRITERS {
			let mut listener = Io::new(listen(&self.name, false)?, BUF)?;
			listener.connect();
			self.listener = Some(listener);
		}
		Ok(())
	}
}

/// A pipe handle and its one operation in flight.
struct Io {
	pipe:    OwnedHandle,
	/// Set once the operation is done.
	event:   OwnedHandle,
	ov:      Box<OVERLAPPED>,
	buf:     Vec<u8>,
	/// Whether the kernel has `ov` (and `buf`).
	pending: bool,
	/// Why the operation could not start.
	failed:  Option<io::Error>,
}

#[allow(
	clippy::non_send_fields_in_send_ty,
	reason = "the OVERLAPPED's raw handle is that of `event`, which goes along"
)]
// SAFETY: as above; an `Io` is used by one thread at a time.
unsafe impl Send for Io {}

impl Io {
	fn new(pipe: OwnedHandle, buf: usize) -> io::Result<Self> {
		// SAFETY: a manual-reset event without a name.
		let event = owned(unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) })?;
		Ok(Self { pipe, event, ov: Box::default(), buf: vec![0; buf], pending: false, failed: None })
	}

	/// Starts an operation, given the handle and what it works with; an
	/// error of its start is one of its result ([`Self::finish`]).
	fn start(&mut self, operation: impl FnOnce(HANDLE, &mut Vec<u8>, *mut OVERLAPPED) -> i32) {
		*self.ov = OVERLAPPED { hEvent: self.event.as_raw_handle(), ..OVERLAPPED::default() };
		let ok = operation(self.pipe.as_raw_handle(), &mut self.buf, &raw mut *self.ov);
		let error = io::Error::last_os_error();
		self.pending = ok != 0 || is_os(&error, ERROR_IO_PENDING) || is_os(&error, ERROR_MORE_DATA);
		if !self.pending {
			self.failed = (!is_os(&error, ERROR_PIPE_CONNECTED)).then_some(error);
			// SAFETY: our own event.
			unsafe { SetEvent(self.event.as_raw_handle()) };
		}
	}

	fn connect(&mut self) {
		// SAFETY: `ov` stays in place until the operation is done.
		self.start(|pipe, _, ov| unsafe { ConnectNamedPipe(pipe, ov) });
	}

	fn read(&mut self) {
		// SAFETY: `ov` and `buf` stay in place until the operation is done.
		self.start(|pipe, buf, ov| unsafe {
			ReadFile(pipe, buf.as_mut_ptr(), buf.len() as u32, ptr::null_mut(), ov)
		});
	}

	fn write(&mut self, mut data: &[u8]) -> io::Result<()> {
		while !data.is_empty() {
			// SAFETY: `data` outlives the operation, which `finish` waits for.
			self.start(|pipe, _, ov| unsafe {
				WriteFile(pipe, data.as_ptr(), data.len() as u32, ptr::null_mut(), ov)
			});
			data = &data[self.finish()?.0..];
		}
		Ok(())
	}

	fn is_done(&self) -> bool {
		// SAFETY: our own event.
		unsafe { WaitForSingleObject(self.event.as_raw_handle(), 0) == WAIT_OBJECT_0 }
	}

	/// Waits for the operation: the bytes it moved, and whether the message
	/// it read goes on.
	fn finish(&mut self) -> io::Result<(usize, bool)> {
		if !std::mem::take(&mut self.pending) {
			return self.failed.take().map_or(Ok((0, false)), Err);
		}
		let mut moved = 0;
		// SAFETY: `ov` is that of the operation started on `pipe`.
		let ok = unsafe {
			GetOverlappedResult(self.pipe.as_raw_handle(), &raw const *self.ov, &raw mut moved, 1)
		};
		if ok != 0 {
			return Ok((moved as usize, false));
		}
		let error = io::Error::last_os_error();
		if is_os(&error, ERROR_MORE_DATA) {
			Ok((moved as usize, true))
		} else {
			Err(error)
		}
	}

	/// Passes on what this writer has written; whether it is still there.
	/// At most twice what the pipe holds at a time, for the others' sake: all
	/// that a writer now closed can have left.
	fn pass_on(&mut self, out: &mut Self) -> io::Result<bool> {
		let mut passed = 0;
		let mut within = false;
		while within || passed < 2 * BUF && self.is_done() {
			let Ok((len, more)) = self.finish() else {
				return Ok(false);
			};
			out.write(&self.buf[..len])?;
			passed += len;
			within = more;
			self.read();
		}
		Ok(true)
	}
}

impl Drop for Io {
	fn drop(&mut self) {
		if self.pending {
			// SAFETY: cancels our own operation; `finish` then waits until the
			// kernel is done with `ov` and `buf`.
			unsafe { CancelIoEx(self.pipe.as_raw_handle(), &raw const *self.ov) };
			let _ = self.finish();
		}
	}
}

/// An instance of the FIFO's pipe, the `first` one only if there is none.
fn listen(name: &[u16], first: bool) -> io::Result<OwnedHandle> {
	let mode = PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE;
	server(name, mode, first, PIPE_UNLIMITED_INSTANCES)
}

fn server(name: &[u16], mode: u32, first: bool, instances: u32) -> io::Result<OwnedHandle> {
	let first = if first {
		FILE_FLAG_FIRST_PIPE_INSTANCE
	} else {
		0
	};
	// SAFETY: `name` is NUL-terminated; null security attributes.
	owned(unsafe {
		CreateNamedPipeW(
			name.as_ptr(),
			PIPE_ACCESS_DUPLEX | first | FILE_FLAG_OVERLAPPED,
			mode | PIPE_REJECT_REMOTE_CLIENTS,
			instances,
			BUF as u32,
			BUF as u32,
			0,
			ptr::null(),
		)
	})
}

fn client(name: &[u16], access: u32, overlapped: bool) -> io::Result<File> {
	let flags = if overlapped { FILE_FLAG_OVERLAPPED } else { 0 };
	// SAFETY: `name` is NUL-terminated; null security attributes.
	owned(unsafe {
		CreateFileW(name.as_ptr(), access, 0, ptr::null(), OPEN_EXISTING, flags, ptr::null_mut())
	})
	.map(File::from)
}

fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
	if handle.is_null() || handle == INVALID_HANDLE_VALUE {
		return Err(io::Error::last_os_error());
	}
	// SAFETY: a fresh, valid handle nobody else owns.
	Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

fn wide(name: &str) -> Vec<u16> {
	name.encode_utf16().chain([0]).collect()
}

fn is_os(error: &io::Error, code: u32) -> bool {
	error.raw_os_error() == Some(code.cast_signed())
}
