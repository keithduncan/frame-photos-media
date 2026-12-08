//! Authenticated byte-range and streaming sources for the headset decoders.

use fp_core::ByteSource;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn valid_bearer(bearer: &str) -> bool {
    bearer.len() == 43
        && bearer
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

pub struct Movie {
    address: SocketAddrV4,
    bearer: String,
    size: u64,
    range: Mutex<Option<Range>>,
}

struct Range {
    offset: u64,
    stream: BufReader<TcpStream>,
}

impl Movie {
    pub fn new(port: u16, size: u64, bearer: &str) -> io::Result<Self> {
        if size == 0 || !valid_bearer(bearer) {
            return Err(io::Error::other("Invalid movie access parameters"));
        }
        Ok(Self {
            address: SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
            bearer: bearer.to_owned(),
            size,
            range: Mutex::default(),
        })
    }

    fn open_range(&self, offset: u64) -> io::Result<Range> {
        let timeout = Some(Duration::from_secs(5));
        let mut tcp = TcpStream::connect_timeout(&self.address.into(), timeout.unwrap())?;
        tcp.set_read_timeout(timeout)?;
        tcp.set_write_timeout(timeout)?;
        write!(
            tcp,
            "GET /movie HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nRange: bytes={}-\r\nConnection: close\r\n\r\n",
            self.address, self.bearer, offset
        )?;
        let mut stream = BufReader::with_capacity(128 * 1024, tcp);
        let mut line = String::new();
        let expected = format!(
            "Content-Range: bytes {offset}-{}/{}",
            self.size - 1,
            self.size
        );
        let mut valid = false;
        {
            let mut headers = stream.by_ref().take(8192);
            headers.read_line(&mut line)?;
            if !line.starts_with("HTTP/1.1 206 ") {
                return Err(io::Error::other("Movie range unavailable"));
            }
            loop {
                line.clear();
                if headers.read_line(&mut line)? == 0 {
                    return Err(io::Error::other("Incomplete movie range headers"));
                }
                if line == "\r\n" {
                    break;
                }
                valid |= line.trim_end().eq_ignore_ascii_case(&expected);
            }
        }
        if !valid {
            return Err(io::Error::other("Unexpected movie range"));
        }
        Ok(Range { offset, stream })
    }
}

pub struct LiveMovie {
    address: SocketAddrV4,
    bearer: String,
    stopped: Arc<AtomicBool>,
    body: Mutex<Option<LiveBody>>,
}

struct LiveSocket {
    socket: TcpStream,
    stopped: Arc<AtomicBool>,
}

impl Read for LiveSocket {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !self.stopped.load(Ordering::Acquire) {
            match self.socket.read(output) {
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                    ) && Instant::now() < deadline => {}
                result => return result,
            }
        }
        Err(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "Live movie closed",
        ))
    }
}

struct LiveBody {
    stream: BufReader<LiveSocket>,
    offset: u64,
    remaining: usize,
    eof: bool,
    needs_delimiter: bool,
}

impl LiveMovie {
    pub fn new(port: u16, bearer: &str, stopped: Arc<AtomicBool>) -> io::Result<Self> {
        if port == 0 || !valid_bearer(bearer) {
            return Err(io::Error::other("Invalid live movie access parameters"));
        }
        Ok(Self {
            address: SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
            bearer: bearer.into(),
            stopped,
            body: Mutex::default(),
        })
    }

    fn open(&self) -> io::Result<LiveBody> {
        let mut socket = TcpStream::connect_timeout(&self.address.into(), Duration::from_secs(5))?;
        socket.set_write_timeout(Some(Duration::from_secs(5)))?;
        socket.set_read_timeout(Some(Duration::from_millis(250)))?;
        write!(
            socket,
            "GET /movie HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
            self.address, self.bearer
        )?;
        let socket = LiveSocket {
            socket,
            stopped: Arc::clone(&self.stopped),
        };
        let mut stream = BufReader::with_capacity(64 * 1024, socket);
        let mut headers = stream.by_ref().take(8192);
        let mut line = String::new();
        headers.read_line(&mut line)?;
        if !line.starts_with("HTTP/1.1 200 ") {
            return Err(io::Error::other("Live movie unavailable"));
        }
        let mut chunked = false;
        loop {
            line.clear();
            if headers.read_line(&mut line)? == 0 || !line.ends_with("\r\n") {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "Incomplete live movie headers",
                ));
            }
            if line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("transfer-encoding") {
                    if chunked || !value.trim().eq_ignore_ascii_case("chunked") {
                        return Err(io::Error::other("Unexpected live movie transfer encoding"));
                    }
                    chunked = true;
                }
                if name.eq_ignore_ascii_case("content-length") {
                    return Err(io::Error::other("Unexpected live movie length"));
                }
            }
        }
        if !chunked {
            return Err(io::Error::other("Missing live movie transfer encoding"));
        }
        Ok(LiveBody {
            stream,
            offset: 0,
            remaining: 0,
            eof: false,
            needs_delimiter: false,
        })
    }
}

impl LiveBody {
    fn delimiter(&mut self) -> io::Result<()> {
        let mut delimiter = [0; 2];
        self.stream.read_exact(&mut delimiter)?;
        if delimiter != *b"\r\n" {
            return Err(io::Error::other("Unexpected live movie chunk delimiter"));
        }
        Ok(())
    }

    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if self.eof || output.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            if self.needs_delimiter {
                self.delimiter()?;
            }
            let mut header = String::new();
            self.stream.by_ref().take(16).read_line(&mut header)?;
            let size = header
                .strip_suffix("\r\n")
                .and_then(|line| usize::from_str_radix(line, 16).ok())
                .filter(|size| *size <= 64 * 1024)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Invalid live movie chunk header",
                    )
                })?;
            if size == 0 {
                self.delimiter()?;
                self.eof = true;
                return Ok(0);
            }
            self.remaining = size;
            self.needs_delimiter = true;
        }
        let count = self.remaining.min(output.len());
        let received = self.stream.read(&mut output[..count])?;
        if received == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Incomplete live movie chunk",
            ));
        }
        self.remaining -= received;
        self.offset += received as u64;
        Ok(received)
    }
}

impl ByteSource for LiveMovie {
    fn size(&self) -> Option<u64> {
        None
    }
    fn streamed(&self) -> bool {
        true
    }
    fn describe(&self) -> String {
        "Frame Photos live movie".into()
    }

    fn read_at(&self, offset: u64, output: &mut [u8]) -> io::Result<usize> {
        let mut slot = self.body.lock().unwrap();
        if offset != slot.as_ref().map_or(0, |body| body.offset) {
            return Err(io::Error::other("Live movies can only be read in order"));
        }
        if output.is_empty() {
            return Ok(0);
        }
        if slot.is_none() {
            *slot = Some(self.open()?);
        }
        slot.as_mut().unwrap().read(output)
    }
}

impl ByteSource for Movie {
    fn size(&self) -> Option<u64> {
        Some(self.size)
    }
    fn efficient_random_access(&self) -> bool {
        true
    }
    fn describe(&self) -> String {
        "Frame Photos movie".to_owned()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if offset >= self.size || buf.is_empty() {
            return Ok(0);
        }
        let mut slot = self.range.lock().unwrap();
        if slot.as_ref().is_none_or(|range| range.offset != offset) {
            *slot = None;
            *slot = Some(self.open_range(offset)?);
        }
        let range = slot.as_mut().unwrap();
        let count = buf
            .len()
            .min((self.size - offset).try_into().unwrap_or(usize::MAX));
        let received = range.stream.read(&mut buf[..count])?;
        if received == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Incomplete movie range body",
            ));
        }
        range.offset += received as u64;
        Ok(received)
    }
}
