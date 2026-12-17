use std::{
    io,
    net::{Shutdown, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{sync_channel, Receiver, SyncSender, TrySendError},
        Arc, Condvar, Mutex,
    },
};

use crate::control_frames::{ControlFrame, ForwardCreditFrame};

use super::{FORWARD_CHUNK_BYTES, FORWARD_STREAM_QUEUE_CHUNKS};

pub(super) const MAX_WINDOW_CHUNKS: u32 = FORWARD_STREAM_QUEUE_CHUNKS as u32;

pub(super) enum StreamCommand {
    Data(Vec<u8>),
    Eof,
    Close,
}

pub(super) struct Stream {
    tx: SyncSender<StreamCommand>,
    socket: Mutex<Option<TcpStream>>,
    pub(super) closed: AtomicBool,
    pub(super) read_eof: AtomicBool,
    pub(super) write_eof: AtomicBool,
    credit: Option<CreditWindow>,
}

impl Stream {
    pub(super) fn new(window: Option<u32>) -> (Arc<Self>, Receiver<StreamCommand>) {
        let capacity = window.map_or(FORWARD_STREAM_QUEUE_CHUNKS, |chunks| chunks as usize + 2);
        let (tx, rx) = sync_channel(capacity);
        let stream = Self {
            tx,
            socket: Mutex::new(None),
            closed: AtomicBool::new(false),
            read_eof: AtomicBool::new(false),
            write_eof: AtomicBool::new(false),
            credit: window.map(CreditWindow::new),
        };
        (Arc::new(stream), rx)
    }

    pub(super) fn attach_socket(&self, socket: &TcpStream) -> io::Result<bool> {
        let mut shutdown_socket = self.socket.lock().unwrap();
        if self.closed.load(Ordering::SeqCst) {
            return Ok(false);
        }
        *shutdown_socket = Some(socket.try_clone()?);
        Ok(true)
    }

    pub(super) fn wait_to_read(&self) -> bool {
        !self.closed.load(Ordering::SeqCst) && self.credit.as_ref().is_none_or(CreditWindow::wait)
    }

    pub(super) fn spend_credit(&self) -> bool {
        self.credit.as_ref().is_none_or(CreditWindow::spend)
    }

    pub(super) fn grant_credit(&self, chunks: u32) -> io::Result<()> {
        if let Some(credit) = &self.credit {
            credit.grant(chunks)?;
        }
        Ok(())
    }

    pub(super) fn push(&self, command: StreamCommand) -> io::Result<bool> {
        if let (Some(credit), StreamCommand::Data(bytes)) = (&self.credit, &command) {
            credit.receive(bytes.len())?;
        }
        Ok(!matches!(
            self.tx.try_send(command),
            Err(TrySendError::Full(_))
        ))
    }

    pub(super) fn credit_after_write(
        &self,
        forward_id: &str,
        stream_id: u32,
    ) -> Option<ControlFrame> {
        if self.credit.as_ref().is_some_and(CreditWindow::written) {
            Some(ControlFrame::ForwardCredit(ForwardCreditFrame {
                forward_id: forward_id.to_owned(),
                stream_id: Some(stream_id),
                chunks: 1,
            }))
        } else {
            None
        }
    }

    pub(super) fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        if let Some(credit) = &self.credit {
            credit.close();
        }
        if let Some(socket) = self.socket.lock().unwrap().take() {
            let _ = socket.shutdown(Shutdown::Both);
        }
        let _ = self.tx.try_send(StreamCommand::Close);
    }
}

struct CreditWindow {
    capacity: u32,
    remaining: Mutex<Option<Remaining>>,
    ready: Condvar,
}

struct Remaining {
    send: u32,
    receive: u32,
}

impl CreditWindow {
    fn new(capacity: u32) -> Self {
        Self {
            capacity,
            remaining: Mutex::new(Some(Remaining {
                send: capacity,
                receive: capacity,
            })),
            ready: Condvar::new(),
        }
    }

    fn wait(&self) -> bool {
        self.ready
            .wait_while(self.remaining.lock().unwrap(), |remaining| {
                remaining
                    .as_ref()
                    .is_some_and(|remaining| remaining.send == 0)
            })
            .unwrap()
            .is_some()
    }

    fn spend(&self) -> bool {
        let mut remaining = self.remaining.lock().unwrap();
        if let Some(remaining) = remaining.as_mut() {
            remaining.send -= 1;
            true
        } else {
            false
        }
    }

    fn grant(&self, chunks: u32) -> io::Result<()> {
        let mut remaining = self.remaining.lock().unwrap();
        if let Some(remaining) = remaining.as_mut() {
            if chunks == 0 || chunks > self.capacity - remaining.send {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid forward stream credit",
                ));
            }
            remaining.send += chunks;
            self.ready.notify_one();
        }
        Ok(())
    }

    fn receive(&self, len: usize) -> io::Result<()> {
        let mut remaining = self.remaining.lock().unwrap();
        if let Some(remaining) = remaining.as_mut() {
            if len == 0 || len > FORWARD_CHUNK_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid forward data chunk size",
                ));
            }
            remaining.receive = remaining.receive.saturating_sub(1);
        }
        Ok(())
    }

    fn written(&self) -> bool {
        let mut remaining = self.remaining.lock().unwrap();
        if let Some(remaining) = remaining.as_mut() {
            remaining.receive = remaining.receive.saturating_add(1);
            return true;
        }
        false
    }

    fn close(&self) {
        *self.remaining.lock().unwrap() = None;
        self.ready.notify_one();
    }
}
