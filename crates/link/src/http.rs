//! The answer to one HTTP/1.1 request on a connection of its own, for a program that sends or downloads a file of any size
//! without keeping it in memory.
use crate::Stream;
use std::io::{self, BufRead, BufReader, Read};

/// The status, the Location, the Content-Length and the body as it comes.
pub type Answer = (u16, String, Option<u64>, Box<dyn Read>);

/// The answer to a request that was sent. Only the status and the headers of `Answer` are read.
pub fn answer(s: Box<dyn Stream>, host: &str, broke: &dyn Fn(io::Error) -> String) -> Result<Answer, String> {
    let mut from = BufReader::with_capacity(64 << 10, s);
    let (mut status, mut location, mut length, mut chunked) = (None, String::new(), None, false);
    for n in 0..=100 {
        let mut line = String::new();
        if Read::by_ref(&mut from).take(8 << 10).read_line(&mut line).map_err(broke)? == 0 {
            return Err(broke(io::ErrorKind::UnexpectedEof.into()));
        }
        let line = line.trim_end();
        match (n, line.split_once(':')) {
            (0, _) => status = line.split(' ').nth(1).and_then(|c| c.parse::<u16>().ok()),
            _ if line.is_empty() => break,
            (100, _) => return Err(format!("{host} answered with too many headers.")),
            (_, Some((key, value))) => match key.to_ascii_lowercase().as_str() {
                "location" => location = value.trim().to_string(),
                "content-length" => length = value.trim().parse::<u64>().ok(),
                "transfer-encoding" => chunked = value.trim().eq_ignore_ascii_case("chunked"),
                _ => {}
            },
            _ => {}
        }
    }
    let status = status.ok_or_else(|| format!("The answer of {host} cannot be read."))?;
    Ok(match (chunked, length) {
        (true, _) => (status, location, None, Box::new(Chunked { from, left: 0, done: false })),
        (false, Some(n)) => (status, location, Some(n), Box::new(from.take(n))),
        (false, None) => (status, location, None, Box::new(from)),
    })
}

/// A body in `Transfer-Encoding: chunked`, which an HTTP/1.1 server may send.
struct Chunked<R> {
    from: R,
    left: u64,
    done: bool,
}

impl<R: BufRead> Read for Chunked<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.left == 0 && !self.done {
            // The end of the chunk before, then the size of this one.
            let mut line = String::new();
            while line.trim().is_empty() {
                line.clear();
                if Read::by_ref(&mut self.from).take(1024).read_line(&mut line)? == 0 {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
            }
            let size = line.trim().split(';').next().unwrap_or_default().trim();
            self.left = u64::from_str_radix(size, 16).map_err(|_| io::Error::other("a chunk size that cannot be read"))?;
            self.done = self.left == 0;
        }
        if self.done || buf.is_empty() {
            return Ok(0);
        }
        let n = Read::by_ref(&mut self.from).take(self.left).read(buf)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.left -= n as u64;
        Ok(n)
    }
}
