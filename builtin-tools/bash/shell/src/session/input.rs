//! The standard input of an interactive session: the bytes its caller sends, read in order by the
//! session's line reader and by the foreground command, as a terminal's input is shared by bash
//! and the program it runs.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Waker};

use brush_core::openfiles::{OpenFile, Stream};

/// The most bytes [`SessionInput::send`] queues that the shell has not read.
const CAPACITY: usize = 64 << 10;

#[derive(Default)]
struct Shared {
    buffer: VecDeque<u8>,
    ended: bool,
    hung_up: bool,
    /// The readers and senders that wait for a change, each once.
    waiting: Vec<Waker>,
    /// The one task that waits for a hang-up; each poll replaces it.
    hang_up_waiter: Option<Waker>,
}

impl Shared {
    /// Wakes `waker` at the next change, unless it already waits.
    fn wait(&mut self, waker: &Waker) {
        if !self.waiting.iter().any(|waiting| waiting.will_wake(waker)) {
            self.waiting.push(waker.clone());
        }
    }
}

/// The session's input. A clone is the same input; [`SessionInput::send`],
/// [`SessionInput::push`], [`SessionInput::end`] and [`SessionInput::hang_up`] are its writing
/// side.
#[derive(Clone, Default)]
pub struct SessionInput(Arc<Mutex<Shared>>);

impl SessionInput {
    fn with<T>(&self, f: impl FnOnce(&mut Shared) -> T) -> T {
        f(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn wake(waiting: Vec<Waker>) {
        for waker in waiting {
            waker.wake();
        }
    }

    /// Adds bytes the caller sent once the input has room for them: it queues at most 64 KiB
    /// that the shell has not read, so a caller that sends faster than the shell reads waits.
    /// Bytes sent after the input ended are dropped.
    pub async fn send(&self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let taken = std::future::poll_fn(|cx| {
                let (poll, waiting) = self.with(|shared| {
                    if shared.ended {
                        return (Poll::Ready(bytes.len()), Vec::new());
                    }
                    let room = CAPACITY.saturating_sub(shared.buffer.len());
                    if room == 0 {
                        shared.wait(cx.waker());
                        return (Poll::Pending, Vec::new());
                    }
                    let count = room.min(bytes.len());
                    shared.buffer.extend(&bytes[..count]);
                    (Poll::Ready(count), std::mem::take(&mut shared.waiting))
                });
                Self::wake(waiting);
                poll
            })
            .await;
            bytes = &bytes[taken..];
        }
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
        let readers = self.with(|shared| {
            shared.ended = true;
            shared.hung_up = hung_up;
            let mut readers = std::mem::take(&mut shared.waiting);
            if hung_up {
                shared.buffer.clear();
                readers.extend(shared.hang_up_waiter.take());
            }
            readers
        });
        Self::wake(readers);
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
            if shared.buffer.is_empty() {
                if shared.ended {
                    return (Poll::Ready(Ok(0)), Vec::new());
                }
                return match cx {
                    Some(cx) => {
                        shared.wait(cx.waker());
                        (Poll::Pending, Vec::new())
                    }
                    None => (
                        Poll::Ready(Err(std::io::ErrorKind::WouldBlock.into())),
                        Vec::new(),
                    ),
                };
            }
            let count = buf.len().min(shared.buffer.len());
            for (slot, byte) in buf.iter_mut().zip(shared.buffer.drain(..count)) {
                *slot = byte;
            }
            // A sender waits for the room this made.
            (Poll::Ready(Ok(count)), std::mem::take(&mut shared.waiting))
        });
        Self::wake(waiting);
        poll
    }

    /// The next line, with its newline; or, when the queue is full and holds no newline, the
    /// part of a line it holds; or what is left before the end of the input. `None` at the end
    /// of the input. The line reader takes no byte past the newline, so the command that the line
    /// runs reads what follows it.
    pub(crate) async fn read_line(&self) -> Option<Vec<u8>> {
        std::future::poll_fn(|cx| {
            let (poll, waiting) = self.with(|shared| {
                let end = match shared.buffer.iter().position(|byte| *byte == b'\n') {
                    Some(newline) => newline + 1,
                    None if shared.ended || shared.buffer.len() >= CAPACITY => shared.buffer.len(),
                    None => {
                        shared.wait(cx.waker());
                        return (Poll::Pending, Vec::new());
                    }
                };
                if end == 0 {
                    return (Poll::Ready(None), Vec::new());
                }
                let line = shared.buffer.drain(..end).collect();
                (Poll::Ready(Some(line)), std::mem::take(&mut shared.waiting))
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
        Some(self.with(|shared| !shared.buffer.is_empty() || shared.ended))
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

#[cfg(test)]
mod tests {
    use super::SessionInput;
    use std::task::{Context, Poll, Waker};

    /// A task that polls again and again while nothing changes waits once, not once per poll.
    #[test]
    fn repeated_polls_keep_one_waiter_each() {
        let input = SessionInput::default();
        let mut cx = Context::from_waker(Waker::noop());
        let mut line = std::pin::pin!(input.read_line());
        #[cfg(target_arch = "wasm32")]
        let mut hang_up = std::pin::pin!(input.clone().hang_up_seen());
        for _ in 0..1000 {
            assert!(line.as_mut().poll(&mut cx).is_pending());
            #[cfg(target_arch = "wasm32")]
            assert!(hang_up.as_mut().poll(&mut cx).is_pending());
        }
        input.with(|shared| {
            assert_eq!(shared.waiting.len(), 1);
            assert_eq!(
                shared.hang_up_waiter.is_some(),
                cfg!(target_arch = "wasm32")
            );
        });
        input.hang_up();
        assert_eq!(line.as_mut().poll(&mut cx), Poll::Ready(None));
        #[cfg(target_arch = "wasm32")]
        assert_eq!(hang_up.as_mut().poll(&mut cx), Poll::Ready(()));
    }
}
