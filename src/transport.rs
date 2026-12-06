use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::sync::mpsc::{self, Receiver, Sender};

/// Reader half of a framed JSON-RPC transport.
pub trait MessageReader: Send {
    /// Read the next framed JSON-RPC message. Returns `Ok(None)` on clean EOF.
    fn read_message(&mut self) -> io::Result<Option<String>>;
}

/// Writer half of a framed JSON-RPC transport.
pub trait MessageWriter: Send {
    /// Write a single framed JSON-RPC message and flush immediately.
    fn write_message(&mut self, msg: &str) -> io::Result<()>;
}

/// Transport abstraction decoupling the MCP server from the underlying IPC/network medium.
/// `StdioTransport` is provided for standard MCP clients; Unix socket and Streamable HTTP
/// transports can implement this trait without touching server or tool logic.
pub trait Transport: Send + 'static {
    fn split(self) -> (Box<dyn MessageReader>, Box<dyn MessageWriter>);
}

/// Line-delimited JSON-RPC transport over standard input/output.
pub struct StdioTransport;

impl StdioTransport {
    pub fn new() -> Self {
        Self
    }
}

impl Default for StdioTransport {
    fn default() -> Self {
        Self::new()
    }
}

struct StdinReader {
    reader: BufReader<io::Stdin>,
}

impl MessageReader for StdinReader {
    fn read_message(&mut self) -> io::Result<Option<String>> {
        let mut line = String::new();
        loop {
            line.clear();
            let n = self.reader.read_line(&mut line)?;
            if n == 0 {
                return Ok(None);
            }
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                return Ok(Some(trimmed.to_string()));
            }
        }
    }
}

struct StdoutWriter {
    writer: BufWriter<io::Stdout>,
}

impl MessageWriter for StdoutWriter {
    fn write_message(&mut self, msg: &str) -> io::Result<()> {
        self.writer.write_all(msg.as_bytes())?;
        self.writer.write_all(b"\n")?;
        self.writer.flush()
    }
}

impl Transport for StdioTransport {
    fn split(self) -> (Box<dyn MessageReader>, Box<dyn MessageWriter>) {
        (
            Box::new(StdinReader {
                reader: BufReader::new(io::stdin()),
            }),
            Box::new(StdoutWriter {
                writer: BufWriter::new(io::stdout()),
            }),
        )
    }
}

/// In-memory channel transport useful for deterministic tests, embedding, and benchmarks.
pub struct ChannelTransport {
    rx: Receiver<String>,
    tx: Sender<String>,
}

pub struct ChannelClientHandle {
    pub tx: Sender<String>,
    pub rx: Receiver<String>,
}

impl ChannelTransport {
    pub fn pair() -> (Self, ChannelClientHandle) {
        let (c2s_tx, c2s_rx) = mpsc::channel();
        let (s2c_tx, s2c_rx) = mpsc::channel();
        (
            Self {
                rx: c2s_rx,
                tx: s2c_tx,
            },
            ChannelClientHandle {
                tx: c2s_tx,
                rx: s2c_rx,
            },
        )
    }
}

struct ChannelReader {
    rx: Receiver<String>,
}

impl MessageReader for ChannelReader {
    fn read_message(&mut self) -> io::Result<Option<String>> {
        Ok(self.rx.recv().ok())
    }
}

struct ChannelWriter {
    tx: Sender<String>,
}

impl MessageWriter for ChannelWriter {
    fn write_message(&mut self, msg: &str) -> io::Result<()> {
        self.tx
            .send(msg.to_string())
            .map_err(|e| io::Error::new(io::ErrorKind::BrokenPipe, e))
    }
}

impl Transport for ChannelTransport {
    fn split(self) -> (Box<dyn MessageReader>, Box<dyn MessageWriter>) {
        (
            Box::new(ChannelReader { rx: self.rx }),
            Box::new(ChannelWriter { tx: self.tx }),
        )
    }
}
