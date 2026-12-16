//! Non-blocking log sink feeding the shared spool writer thread.

use super::StorageManager;
use std::{
    io::{self, Write},
    sync::Arc,
};

#[derive(Clone)]
pub struct SpoolLogSink {
    pub(super) storage: Arc<StorageManager>,
    pub(super) stream: &'static str,
}

impl SpoolLogSink {
    pub fn send_line(&self, line: String) {
        if let Err(err) = self.storage.append_log_line(self.stream, &line) {
            self.storage
                .trigger_stop(&format!("{} log enqueue failed: {err}", self.stream));
        }
    }
}

pub struct SpoolLogWriter {
    sink: SpoolLogSink,
    buf: Vec<u8>,
}

impl Write for SpoolLogWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(data);
        while let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
            let line = String::from_utf8_lossy(&self.buf[..pos]).into_owned();
            self.buf.drain(..=pos);
            if !line.is_empty() {
                self.sink.send_line(line);
            }
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.buf.is_empty() {
            let line = String::from_utf8_lossy(&self.buf).into_owned();
            self.buf.clear();
            if !line.is_empty() {
                self.sink.send_line(line);
            }
        }
        Ok(())
    }
}

impl Drop for SpoolLogWriter {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SpoolLogSink {
    type Writer = SpoolLogWriter;
    fn make_writer(&'a self) -> Self::Writer {
        SpoolLogWriter {
            sink: self.clone(),
            buf: Vec::with_capacity(256),
        }
    }
}
