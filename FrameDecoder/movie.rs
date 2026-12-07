//! Authenticated byte-range source shared by the CPU fallback and GPU decoder.

use fp_core::ByteSource;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpStream};
use std::sync::Mutex;
use std::time::Duration;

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
        if size == 0
            || bearer.len() != 43
            || !bearer
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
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
