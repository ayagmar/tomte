//! Loopback dashboard client. Keep the SSE stream open only until its first frame.
use std::{
    io::{BufRead, BufReader, Write},
    net::TcpStream,
    time::Duration,
};

pub fn request(host: &str, method: &str, path: &str, headers: &str) -> BufReader<TcpStream> {
    exchange(host, method, path, headers, "")
}
pub fn exchange(
    host: &str,
    method: &str,
    path: &str,
    headers: &str,
    body: &str,
) -> BufReader<TcpStream> {
    let mut s = TcpStream::connect(host).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    write!(s, "{method} {path} HTTP/1.1\r\n{headers}\r\n{body}").unwrap();
    BufReader::new(s)
}
pub fn frame(r: &mut impl BufRead) -> Vec<String> {
    let mut lines = r.lines().map(|s| s.unwrap());
    assert_eq!(lines.next().as_deref(), Some("HTTP/1.1 200 OK"));
    for line in lines.by_ref() {
        if line.is_empty() {
            break;
        }
    }
    next_frame(r)
}
pub fn next_frame(r: &mut impl BufRead) -> Vec<String> {
    r.lines()
        .map(|s| s.unwrap())
        .take_while(|s| !s.is_empty())
        .collect()
}
