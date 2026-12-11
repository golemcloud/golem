//! The standard input of an interactive session: the bytes its caller sends, read in order by the
//! session's line reader and by the foreground command, as a terminal's input is shared by bash
//! and the program it runs. An end of input (Ctrl+D) takes its place among the bytes, as a
//! terminal queues it. An end of input that arrives while a line runs belongs to that line: the
//! line's command reads it, or it is dropped when the line ends.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Waker};

use brush_core::openfiles::{OpenFile, Stream};

/// One end of input in the queue.
struct EndOfInput {
    /// The number of buffered bytes before it.
    at: usize,
    /// Whether it arrived while a line ran.
    of_line: bool,
}

#[derive(Default)]
struct Shared {
    buffer: VecDeque<u8>,
    ends_of_input: VecDeque<EndOfInput>,
    /// Whether a line runs (see [`SessionInput::line_started`]).
    line_runs: bool,
    ended: bool,
    hung_up: bool,
    readers: Vec<Waker>,
}

/// The session's input. A clone is the same input; [`SessionInput::push`],
/// [`SessionInput::end`] and [`SessionInput::hang_up`] are its writing side.
#[derive(Clone, Default)]
pub struct SessionInput(Arc<Mutex<Shared>>);

impl Shared {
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

impl SessionInput {
    fn with<T>(&self, f: impl FnOnce(&mut Shared) -> T) -> T {
        f(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn wake(readers: Vec<Waker>) {
        for reader in readers {
            reader.wake();
        }
    }

    /// Adds bytes the caller sent.
    pub fn push(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let readers = self.with(|shared| {
            shared.buffer.extend(bytes);
            std::mem::take(&mut shared.readers)
        });
        Self::wake(readers);
    }

    /// Marks the end of the caller's input: reads return what is left, then end of file.
    pub fn end(&self) {
        self.close(false);
    }

    /// Marks the caller's input as failed, as a terminal that goes away: reads return what is
    /// left, then end of file, and the session then ends as bash does on a hang-up.
    pub fn hang_up(&self) {
        self.close(true);
    }

    /// Whether the input ended by [`SessionInput::hang_up`].
    pub(crate) fn hung_up(&self) -> bool {
        self.with(|shared| shared.hung_up)
    }

    fn close(&self, hung_up: bool) {
        let readers = self.with(|shared| {
            shared.ended = true;
            shared.hung_up = hung_up;
            std::mem::take(&mut shared.readers)
        });
        Self::wake(readers);
    }

    /// Ends the input once, after the bytes already sent: the read that reaches it reads end of
    /// file, and later reads wait for more input, as after Ctrl+D at a terminal. While a line
    /// runs, the end of input is that line's: if no command of the line reads it, it is dropped
    /// when the line ends, and the prompt reads the bytes after it.
    pub fn end_of_input(&self) {
        let readers = self.with(|shared| {
            let end = EndOfInput {
                at: shared.buffer.len(),
                of_line: shared.line_runs,
            };
            shared.ends_of_input.push_back(end);
            std::mem::take(&mut shared.readers)
        });
        Self::wake(readers);
    }

    /// Drops everything sent and not read yet, ends of input included.
    pub fn discard(&self) {
        self.with(|shared| {
            shared.buffer.clear();
            shared.ends_of_input.clear();
        });
    }

    /// Marks that a line starts to run: an end of input from now on belongs to the line.
    pub(crate) fn line_started(&self) {
        self.with(|shared| shared.line_runs = true);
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
        self.with(|shared| {
            if buf.is_empty() {
                return Poll::Ready(Ok(0));
            }
            if shared.take_end_of_input() {
                return Poll::Ready(Ok(0));
            }
            if shared.buffer.is_empty() {
                if shared.ended {
                    return Poll::Ready(Ok(0));
                }
                return match cx {
                    Some(cx) => {
                        shared.readers.push(cx.waker().clone());
                        Poll::Pending
                    }
                    None => Poll::Ready(Err(std::io::ErrorKind::WouldBlock.into())),
                };
            }
            let count = buf.len().min(shared.readable());
            for (slot, byte) in buf.iter_mut().zip(shared.take(count)) {
                *slot = byte;
            }
            Poll::Ready(Ok(count))
        })
    }

    /// The next line, with its newline, or what is left before an end of input or the end of the
    /// input; `None` at an end of input on an empty line, and at the end of the input. The line
    /// reader takes no byte past the newline, so the command that the line runs reads what follows
    /// it.
    pub(crate) async fn read_line(&self) -> Option<Vec<u8>> {
        std::future::poll_fn(|cx| {
            self.with(|shared| {
                let readable = shared.readable();
                if let Some(end) = shared
                    .buffer
                    .iter()
                    .take(readable)
                    .position(|byte| *byte == b'\n')
                {
                    return Poll::Ready(Some(shared.take(end + 1).collect()));
                }
                if !shared.ends_of_input.is_empty() {
                    let line: Vec<u8> = shared.take(readable).collect();
                    shared.take_end_of_input();
                    return Poll::Ready((!line.is_empty()).then_some(line));
                }
                if shared.ended {
                    return Poll::Ready(
                        (!shared.buffer.is_empty()).then(|| shared.buffer.drain(..).collect()),
                    );
                }
                shared.readers.push(cx.waker().clone());
                Poll::Pending
            })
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
        Some(Arc::as_ptr(&self.0).addr())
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
