//! The standard input of an interactive session: the bytes its caller sends, read in order by the
//! session's line reader and by the foreground command, as a terminal's input is shared by bash
//! and the program it runs. The caller's control items come through the same handle (see
//! [`SessionInput::control`]), so each acts after the bytes sent before it and before the bytes
//! sent after it, as a terminal acts on Ctrl+C and Ctrl+D in the order they are typed. An end of
//! input (Ctrl+D) takes its place among the bytes, as a terminal queues it. An end of input that
//! arrives while a line runs belongs to that line: the line's command reads it, or it is dropped
//! when the line ends.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Waker};

use brush_core::openfiles::{OpenFile, Stream};

use super::ControlItem;

/// While the shell has more bytes than this to read, [`SessionInput::send`] waits.
const CAPACITY: usize = 64 << 10;

/// The number of the next [`SessionInput`] handle.
static NEXT_HANDLE: AtomicUsize = AtomicUsize::new(0);

/// One end of input in the queue.
struct EndOfInput {
    /// The number of buffered bytes before it.
    at: usize,
    /// Whether it arrived while a line ran.
    of_line: bool,
}

/// What [`SessionInput::read_line`] gives once after a cancel that came while the line reader
/// held part of a command.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Cancelled;

#[derive(Default)]
struct Shared {
    buffer: VecDeque<u8>,
    ends_of_input: VecDeque<EndOfInput>,
    /// Whether a line runs (see [`SessionInput::line_started`]).
    line_runs: bool,
    /// Whether the shell expands a prompt (see [`SessionInput::prompt_started`]).
    prompt_runs: bool,
    /// Whether a cancel came while the shell expanded the prompt.
    prompt_cancelled: bool,
    /// Whether the line reader has read part of a command since the `$` prompt (see
    /// [`SessionInput::new_command`]).
    command_begun: bool,
    /// Whether the line reader holds part of a line, with no end of input after it yet.
    line_begun: bool,
    /// Whether a cancel came while the line reader held part of a command, or stopped a prompt's
    /// expansion, and the line reader has not seen it yet.
    cancelled: bool,
    ended: bool,
    hung_up: bool,
    /// The readers and senders that wait for a change: one waker for each handle, which each
    /// poll through that handle replaces.
    waiting: Vec<(usize, Waker)>,
    /// The one task that waits for a hang-up; each poll replaces it.
    hang_up_waiter: Option<Waker>,
    /// The shell's processes; a cancel interrupts their process `$$`, the command that runs.
    #[cfg(target_arch = "wasm32")]
    processes: Option<brush_core::process_table::ProcessTable>,
}

impl Shared {
    /// Wakes `waker` at the next change, in place of the waker that `handle` left before.
    fn wait(&mut self, handle: usize, waker: &Waker) {
        match self
            .waiting
            .iter_mut()
            .find(|(waiting, _)| *waiting == handle)
        {
            Some((_, waiting)) => waiting.clone_from(waker),
            None => self.waiting.push((handle, waker.clone())),
        }
    }

    /// The bytes before the next end of input.
    fn readable(&self) -> usize {
        self.ends_of_input
            .front()
            .map_or(self.buffer.len(), |end| end.at)
    }

    /// Takes the next `count` readable bytes.
    fn take(&mut self, count: usize) -> std::collections::vec_deque::Drain<'_, u8> {
        for end in &mut self.ends_of_input {
            end.at -= count;
        }
        self.buffer.drain(..count)
    }

    /// Takes the end of input in front of the readable bytes, if there is one.
    fn take_end_of_input(&mut self) -> bool {
        self.ends_of_input.front().is_some_and(|end| end.at == 0)
            && self.ends_of_input.pop_front().is_some()
    }
}

/// The session's input. A clone is the same input, through a handle of its own: each handle
/// waits for at most one task, as a reader, a sender or the line reader each holds one.
/// [`SessionInput::send`], [`SessionInput::push`], [`SessionInput::control`],
/// [`SessionInput::end`] and [`SessionInput::hang_up`] are its writing side.
pub struct SessionInput {
    shared: Arc<Mutex<Shared>>,
    handle: usize,
}

impl Default for SessionInput {
    fn default() -> Self {
        Self::handle_of(Arc::default())
    }
}

impl Clone for SessionInput {
    fn clone(&self) -> Self {
        Self::handle_of(self.shared.clone())
    }
}

impl SessionInput {
    fn handle_of(shared: Arc<Mutex<Shared>>) -> Self {
        let handle = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
        Self { shared, handle }
    }

    fn with<T>(&self, f: impl FnOnce(&mut Shared) -> T) -> T {
        f(&mut self.shared.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn wake(waiting: Vec<(usize, Waker)>) {
        for (_, waker) in waiting {
            waker.wake();
        }
    }

    /// Adds bytes the caller sent at once, before any later control item, and returns a future
    /// that waits while more than 64 KiB is queued that the shell has not read, so a caller that
    /// sends faster than the shell reads waits. Bytes sent after the input ended are dropped.
    pub fn send<'a>(&'a self, bytes: &[u8]) -> impl Future<Output = ()> + use<'a> {
        let waiting = self.with(|shared| {
            if shared.ended || bytes.is_empty() {
                return Vec::new();
            }
            shared.buffer.extend(bytes);
            std::mem::take(&mut shared.waiting)
        });
        Self::wake(waiting);
        std::future::poll_fn(move |cx| {
            self.with(|shared| {
                if shared.ended || shared.buffer.len() <= CAPACITY {
                    return Poll::Ready(());
                }
                shared.wait(self.handle, cx.waker());
                Poll::Pending
            })
        })
    }

    /// Adds bytes at once, however many the shell has not read yet: for a caller that has the
    /// whole input before the session starts.
    pub fn push(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let waiting = self.with(|shared| {
            shared.buffer.extend(bytes);
            std::mem::take(&mut shared.waiting)
        });
        Self::wake(waiting);
    }

    /// Marks the end of the caller's input: reads return what is left, then end of file.
    pub fn end(&self) {
        self.close(false);
    }

    /// Marks the caller's input as failed, as a terminal that goes away: what the shell has not
    /// read yet is lost, reads return end of file, and the session ends as bash does on a
    /// hang-up.
    pub fn hang_up(&self) {
        self.close(true);
    }

    /// Whether the input ended by [`SessionInput::hang_up`].
    pub(crate) fn hung_up(&self) -> bool {
        self.with(|shared| shared.hung_up)
    }

    /// Completes once the input hangs up.
    #[cfg(target_arch = "wasm32")]
    pub(crate) async fn hang_up_seen(self) {
        std::future::poll_fn(|cx| {
            self.with(|shared| {
                if shared.hung_up {
                    return Poll::Ready(());
                }
                shared.hang_up_waiter = Some(cx.waker().clone());
                Poll::Pending
            })
        })
        .await;
    }

    fn close(&self, hung_up: bool) {
        let (readers, hang_up_waiter) = self.with(|shared| {
            shared.ended = true;
            shared.hung_up = hung_up;
            let hang_up_waiter = if hung_up {
                shared.buffer.clear();
                shared.ends_of_input.clear();
                shared.hang_up_waiter.take()
            } else {
                None
            };
            (std::mem::take(&mut shared.waiting), hang_up_waiter)
        });
        Self::wake(readers);
        if let Some(waker) = hang_up_waiter {
            waker.wake();
        }
    }

    /// Acts on a control item of the caller at once: after the bytes sent before it, and before
    /// the bytes sent after it, as a terminal acts on Ctrl+C and Ctrl+D in the order they are
    /// typed. While a line runs, `cancel` drops everything sent and not read yet, ends of input
    /// included, as a terminal flushes its input on Ctrl+C. It sends INT to the command that runs
    /// and everything it started: without an INT trap the command ends with status 130, and the
    /// session reads its next command; with one, the trap runs and the command goes on. While
    /// the shell expands a prompt, `cancel` acts in the same way on what the expansion runs:
    /// without an INT trap the expansion stops, and the line reader drops the unfinished command
    /// and starts a new prompt with `$?` 130. Once the line reader holds part of a command (at
    /// the `>` prompt, or part of a long line), `cancel` also drops what was sent, and sends no
    /// signal: the line reader drops the unfinished command, and `$?` becomes 130, as in bash
    /// without an INT trap. At the `$` prompt, before the line reader has read any of the next
    /// command, `cancel` changes nothing: the input sent before it runs, and `$?` stays.
    /// `end-of-input` ends the input of the command that runs once; at the prompt it ends the
    /// session (see [`super::Session::interact`]). `hang-up` has no effect yet.
    pub fn control(&self, item: ControlItem) {
        match item {
            ControlItem::Cancel => {
                if !self
                    .with(|shared| shared.line_runs || shared.prompt_runs || shared.command_begun)
                {
                    return;
                }
                self.discard();
                #[cfg(target_arch = "wasm32")]
                if let Some(table) = self.with(|shared| shared.processes.clone()) {
                    use brush_core::execution::process::{self, signals};
                    process::signal_process_group(&table, table.shell_pid(), signals::INT);
                }
            }
            ControlItem::EndOfInput => self.end_of_input(),
            ControlItem::HangUp => log::info!("hang-up received; it has no effect"),
        }
    }

    /// Lets a cancel interrupt the command that runs as process `$$` of `table`.
    #[cfg(target_arch = "wasm32")]
    pub(crate) fn interrupt_in(&self, table: brush_core::process_table::ProcessTable) {
        self.with(|shared| shared.processes = Some(table));
    }

    /// Ends the input once, after the bytes already sent: the read that reaches it reads end of
    /// file, and later reads wait for more input, as after Ctrl+D at a terminal. While a line
    /// runs, the end of input is that line's: if no command of the line reads it, it is dropped
    /// when the line ends, and the prompt reads the bytes after it.
    fn end_of_input(&self) {
        let waiting = self.with(|shared| {
            let end = EndOfInput {
                at: shared.buffer.len(),
                of_line: shared.line_runs,
            };
            shared.ends_of_input.push_back(end);
            std::mem::take(&mut shared.waiting)
        });
        Self::wake(waiting);
    }

    /// Drops everything sent and not read yet, ends of input included, as a terminal flushes its
    /// input on Ctrl+C. What is sent later is kept. While no line runs and no prompt expands, the
    /// line reader also drops the part of a command it has read (see [`SessionInput::read_line`]).
    fn discard(&self) {
        let waiting = self.with(|shared| {
            shared.buffer.clear();
            shared.ends_of_input.clear();
            shared.cancelled |= !shared.line_runs && !shared.prompt_runs;
            shared.prompt_cancelled |= shared.prompt_runs;
            // A sender waits for the room this made, and the line reader for the cancel.
            std::mem::take(&mut shared.waiting)
        });
        Self::wake(waiting);
    }

    /// Marks that the `$` prompt asks for a new command: until the line reader reads part of it,
    /// a cancel changes nothing.
    pub(crate) fn new_command(&self) {
        self.with(|shared| {
            shared.command_begun = false;
            shared.line_begun = false;
        });
    }

    /// Marks that the shell starts to expand a prompt: a cancel then sends INT to what the
    /// expansion runs, as to a line that runs.
    pub(crate) fn prompt_started(&self) {
        self.with(|shared| {
            shared.prompt_runs = true;
            shared.prompt_cancelled = false;
        });
    }

    /// Marks that the run that expands the prompt ended, also while the shell stops the jobs it
    /// left or its output still waits for the caller: a cancel from now on acts as at the prompt.
    pub(crate) fn prompt_ended(&self) {
        self.with(|shared| {
            shared.prompt_runs = false;
            shared.prompt_cancelled = false;
        });
    }

    /// Marks that INT stopped the prompt's expansion. When a cancel sent it, the line reader drops
    /// the unfinished command at its next read, as after a cancel at the `>` prompt, and this
    /// returns true.
    #[cfg(target_arch = "wasm32")]
    pub(crate) fn prompt_stopped(&self) -> bool {
        self.with(|shared| {
            shared.cancelled |= shared.prompt_cancelled;
            shared.prompt_cancelled
        })
    }

    /// Marks that a line starts to run: an end of input from now on belongs to the line.
    pub(crate) fn line_started(&self) {
        self.with(|shared| shared.line_runs = true);
    }

    /// Marks that a line runs, as [`super::Session::interact`] does while it runs one: for the
    /// tests of a caller that feeds the input.
    #[cfg(feature = "test-support")]
    pub fn start_line(&self) {
        self.line_started();
    }

    /// Marks that the line ended, and drops the ends of input of the line that no command read.
    pub(crate) fn line_ended(&self) {
        self.with(|shared| {
            shared.line_runs = false;
            shared.ends_of_input.retain(|end| !end.of_line);
        });
    }

    /// The input as a descriptor a command reads from.
    pub(crate) fn open_file(&self) -> OpenFile {
        OpenFile::Stream(Box::new(self.clone()))
    }

    fn poll_bytes(&self, cx: Option<&Context<'_>>, buf: &mut [u8]) -> Poll<std::io::Result<usize>> {
        let (poll, waiting) = self.with(|shared| {
            if buf.is_empty() {
                return (Poll::Ready(Ok(0)), Vec::new());
            }
            if shared.take_end_of_input() {
                return (Poll::Ready(Ok(0)), Vec::new());
            }
            if shared.buffer.is_empty() {
                if shared.ended {
                    return (Poll::Ready(Ok(0)), Vec::new());
                }
                return match cx {
                    Some(cx) => {
                        shared.wait(self.handle, cx.waker());
                        (Poll::Pending, Vec::new())
                    }
                    None => (
                        Poll::Ready(Err(std::io::ErrorKind::WouldBlock.into())),
                        Vec::new(),
                    ),
                };
            }
            let count = buf.len().min(shared.readable());
            for (slot, byte) in buf.iter_mut().zip(shared.take(count)) {
                *slot = byte;
            }
            // A sender waits for the room this made.
            (Poll::Ready(Ok(count)), std::mem::take(&mut shared.waiting))
        });
        Self::wake(waiting);
        poll
    }

    /// The next line, with its newline; or, when the queue is full and holds no newline, the
    /// part of a line it holds; or what is left before an end of input or the end of the input.
    /// `None` at an end of input on an empty line, and at the end of the input. An end of input
    /// right after part of a line ends no line, whether it comes with those bytes or after the
    /// line reader took them. The line reader takes no byte past the newline, so the command
    /// that the line runs reads what follows it. Bytes it returns begin a command (see
    /// [`SessionInput::new_command`]). [`Cancelled`] once after a cancel that came while it held
    /// part of a command, which it then holds no more.
    pub(crate) async fn read_line(&self) -> Result<Option<Vec<u8>>, Cancelled> {
        std::future::poll_fn(|cx| {
            let (poll, waiting) = self.with(|shared| {
                if std::mem::take(&mut shared.cancelled) {
                    shared.command_begun = false;
                    shared.line_begun = false;
                    return (Poll::Ready(Err(Cancelled)), Vec::new());
                }
                if shared.line_begun && shared.take_end_of_input() {
                    shared.line_begun = false;
                }
                let readable = shared.readable();
                let end = match shared
                    .buffer
                    .iter()
                    .take(readable)
                    .position(|byte| *byte == b'\n')
                {
                    Some(newline) => newline + 1,
                    None if !shared.ends_of_input.is_empty() => {
                        let line: Vec<u8> = shared.take(readable).collect();
                        shared.take_end_of_input();
                        shared.line_begun = false;
                        let line = (!line.is_empty()).then_some(line);
                        shared.command_begun |= line.is_some();
                        return (Poll::Ready(Ok(line)), std::mem::take(&mut shared.waiting));
                    }
                    None if shared.ended || shared.buffer.len() >= CAPACITY => shared.buffer.len(),
                    None => {
                        shared.wait(self.handle, cx.waker());
                        return (Poll::Pending, Vec::new());
                    }
                };
                if end == 0 {
                    return (Poll::Ready(Ok(None)), Vec::new());
                }
                let line: Vec<u8> = shared.take(end).collect();
                shared.command_begun = true;
                shared.line_begun = line.last() != Some(&b'\n');
                (
                    Poll::Ready(Ok(Some(line))),
                    std::mem::take(&mut shared.waiting),
                )
            });
            Self::wake(waiting);
            poll
        })
        .await
    }
}

impl std::io::Read for SessionInput {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self.poll_bytes(None, buf) {
            Poll::Ready(result) => result,
            Poll::Pending => Err(std::io::ErrorKind::WouldBlock.into()),
        }
    }
}

impl std::io::Write for SessionInput {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::from_raw_os_error(libc::EBADF))
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Stream for SessionInput {
    fn poll_read(&mut self, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<std::io::Result<usize>> {
        self.poll_bytes(Some(cx), buf)
    }

    fn input_ready(&self) -> Option<bool> {
        Some(self.with(|shared| {
            !shared.buffer.is_empty() || !shared.ends_of_input.is_empty() || shared.ended
        }))
    }

    fn file_kind(&self) -> Option<brush_core::openfiles::StreamKind> {
        Some(brush_core::openfiles::StreamKind::Fifo)
    }

    fn clone_box(&self) -> Box<dyn Stream> {
        Box::new(self.clone())
    }

    fn target_id(&self) -> Option<usize> {
        Some(Arc::as_ptr(&self.shared).addr())
    }

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    #[cfg(unix)]
    fn try_clone_to_owned(&self) -> Result<std::os::fd::OwnedFd, brush_core::Error> {
        Err(brush_core::error::ErrorKind::CannotConvertToNativeFd.into())
    }

    #[cfg(unix)]
    fn try_borrow_as_fd(&self) -> Result<std::os::fd::BorrowedFd<'_>, brush_core::Error> {
        Err(brush_core::error::ErrorKind::CannotConvertToNativeFd.into())
    }
}

#[cfg(test)]
mod tests {
    use super::SessionInput;
    use brush_core::openfiles::Stream as _;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll, Waker};

    /// A task that counts its wake-ups.
    #[derive(Default)]
    struct Task(AtomicUsize);

    impl std::task::Wake for Task {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// A reader that polls again and again while nothing changes waits once, not once per poll,
    /// even when each poll brings a waker that `Waker::will_wake` does not match, as an executor's
    /// waker may be. The last waker of each reader is woken once at the change.
    #[test]
    fn repeated_polls_keep_one_waiter_each() {
        let input = SessionInput::default();
        let mut command = input.clone();
        let mut line = std::pin::pin!(input.read_line());
        #[cfg(target_arch = "wasm32")]
        let mut hang_up = std::pin::pin!(input.clone().hang_up_seen());
        let mut task = Arc::new(Task::default());
        for _ in 0..1000 {
            task = Arc::new(Task::default());
            let waker = Waker::from(task.clone());
            let mut cx = Context::from_waker(&waker);
            assert!(line.as_mut().poll(&mut cx).is_pending());
            assert!(command.poll_read(&mut cx, &mut [0; 1]).is_pending());
            #[cfg(target_arch = "wasm32")]
            assert!(hang_up.as_mut().poll(&mut cx).is_pending());
        }
        input.with(|shared| {
            assert_eq!(shared.waiting.len(), 2);
            assert_eq!(
                shared.hang_up_waiter.is_some(),
                cfg!(target_arch = "wasm32")
            );
        });
        input.hang_up();
        let readers = if cfg!(target_arch = "wasm32") { 3 } else { 2 };
        assert_eq!(task.0.load(Ordering::Relaxed), readers);
        let mut cx = Context::from_waker(Waker::noop());
        assert_eq!(line.as_mut().poll(&mut cx), Poll::Ready(Ok(None)));
        assert!(matches!(
            command.poll_read(&mut cx, &mut [0; 1]),
            Poll::Ready(Ok(0))
        ));
        #[cfg(target_arch = "wasm32")]
        assert_eq!(hang_up.as_mut().poll(&mut cx), Poll::Ready(()));
    }
}
