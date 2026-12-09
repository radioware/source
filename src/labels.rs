/*
 * Radioware Source
 * Copyright (C) 2026 Luca Cireddu <sardylan@gmail.com>
 *
 * This program is free software: you can redistribute it and/or modify it under
 * the terms of the GNU General Public License as published by the Free Software
 * Foundation, version 3.
 *
 * This program is distributed in the hope that it will be useful, but WITHOUT
 * ANY WARRANTY; without even the implied warranty of MERCHANTABILITY or FITNESS
 * FOR A PARTICULAR PURPOSE. See the GNU General Public License for more details.
 *
 * You should have received a copy of the GNU General Public License along with
 * this program. If not, see <https://www.gnu.org/licenses/>.
 *
 */

//! Scan-frequency labels from rtl_airband.
//!
//! rtl_airband's PCM (`udp_stream`) output carries no tag saying which frequency is active, but
//! its Icecast output can (`send_scan_freq_tags = true`). This module is a minimal fake Icecast
//! server: point a second rtl_airband `icecast` output at `label_bind`, and it accepts the
//! stream, throws the MP3 away and keeps only the `song` metadata, which is the channel label.
//!
//! What libshout 2.4.6 sends (captured on the source Pi):
//! - `SOURCE /<mount> HTTP/1.0` without auth (a probe), then again with Basic auth followed by
//!   the MP3 body. A bare `200 OK` satisfies both; not advertising PUT keeps it off the
//!   `PUT` + `Expect: 100-continue` path.
//! - for each metadata update, two short connections (without, then with auth) each carrying
//!   `GET /admin/metadata?mode=updinfo&charset=UTF-8&mount=%2f<mount>&song=<percent-encoded>`.
//!
//! rtl_airband only sends a tag when the squelch opens on a different frequency than the last
//! one tagged, and never clears it, so the label means "last active channel". It is forwarded on
//! the audio socket as a label datagram (see [`label_packet`]) when it changes and repeated every
//! `label_repeat` seconds so listeners that join later, or lose a datagram, still get it.

use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::Duration;
use tracing::{debug, info, warn};

/// First two bytes of a label datagram. As an Opus packet this is TOC code 3 with a frame count
/// of 0, which RFC 6716 (section 3.2.5) forbids, so no encoder ever produces it: receivers can
/// tell label datagrams from audio by these bytes alone.
pub(crate) const LABEL_MAGIC: [u8; 2] = [0xFF, 0x00];
/// Datagram type after the magic: 0x01 = current scan label, UTF-8, no terminator.
pub(crate) const LABEL_TYPE: u8 = 0x01;
/// Longest label sent, in bytes (cut at a character boundary).
const MAX_LABEL_BYTES: usize = 200;
/// Largest request head accepted from libshout.
const MAX_HEAD_BYTES: usize = 8192;

/// Builds a label datagram: `FF 00 01 <label as UTF-8>`.
pub(crate) fn label_packet(label: &str) -> Vec<u8> {
    let mut end = label.len().min(MAX_LABEL_BYTES);
    while !label.is_char_boundary(end) {
        end -= 1;
    }
    let mut packet = Vec::with_capacity(3 + end);
    packet.extend_from_slice(&LABEL_MAGIC);
    packet.push(LABEL_TYPE);
    packet.extend_from_slice(&label.as_bytes()[..end]);
    packet
}

/// Accepts rtl_airband's Icecast connections on `bind` and sends every label it reports.
pub(crate) fn listen(listener: TcpListener, bind: &str, labels: Sender<String>) {
    info!("Label listener on {}", bind);
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let labels = labels.clone();
                std::thread::spawn(move || {
                    if let Err(e) = handle(stream, &labels) {
                        debug!("Label connection ended: {}", e);
                    }
                });
            }
            Err(e) => warn!("Label listener accept failed: {}", e),
        }
    }
}

/// Sends the current label on `sck` to `output_host` whenever it changes, and again every
/// `repeat`. Returns when every label sender is gone.
pub(crate) fn forward(
    labels: Receiver<String>,
    sck: UdpSocket,
    output_host: String,
    repeat: Duration,
) {
    let mut current: Option<String> = None;
    loop {
        match labels.recv_timeout(repeat) {
            Ok(label) => {
                // libshout sends every update twice; only a real change goes out at once.
                if current.as_deref() == Some(label.as_str()) {
                    continue;
                }
                info!("Scan label: {}", label);
                current = Some(label);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        if let Some(label) = &current {
            if let Err(e) = sck.send_to(&label_packet(label), &output_host) {
                warn!("Sending label failed: {}", e);
            }
        }
    }
}

fn handle(mut stream: TcpStream, labels: &Sender<String>) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let (head, _rest) = read_head(&mut stream)?;
    let request = parse_request(&head);
    if let Request::Metadata(Some(song)) = &request {
        let _ = labels.send(song.clone());
    }
    stream.write_all(b"HTTP/1.0 200 OK\r\nServer: radioware-source\r\n\r\n")?;

    match request {
        Request::Source => {
            // The MP3 stream: read and discard until rtl_airband disconnects.
            stream.set_read_timeout(None)?;
            let mut sink = [0u8; 4096];
            loop {
                match stream.read(&mut sink) {
                    Ok(0) => return Ok(()),
                    Ok(_) => {}
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
        }
        Request::Metadata(_) | Request::Other => Ok(()),
    }
}

/// Reads up to the end of the request head. Returns the head and any bytes read past it.
fn read_head(stream: &mut TcpStream) -> std::io::Result<(String, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let rest = buf.split_off(end + 4);
            return Ok((String::from_utf8_lossy(&buf).into_owned(), rest));
        }
        if buf.len() > MAX_HEAD_BYTES {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                "request head too long",
            ));
        }
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Err(std::io::Error::new(
                ErrorKind::UnexpectedEof,
                "closed before request head",
            ));
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

#[derive(Debug, PartialEq)]
enum Request {
    /// `SOURCE` or `PUT`: the audio stream.
    Source,
    /// `GET /admin/metadata?mode=updinfo...`, with its `song` if present.
    Metadata(Option<String>),
    Other,
}

fn parse_request(head: &str) -> Request {
    let mut parts = head.lines().next().unwrap_or("").split(' ');
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    match method {
        "SOURCE" | "PUT" => Request::Source,
        "GET" => {
            let (path, query) = target.split_once('?').unwrap_or((target, ""));
            if path != "/admin/metadata" {
                return Request::Other;
            }
            let params: Vec<(String, String)> = query
                .split('&')
                .filter_map(|p| p.split_once('='))
                .map(|(k, v)| (percent_decode(k), percent_decode(v)))
                .collect();
            if !params.iter().any(|(k, v)| k == "mode" && v == "updinfo") {
                return Request::Other;
            }
            let song = params
                .into_iter()
                .find(|(k, _)| k == "song")
                .map(|(_, v)| v.trim().to_string())
                .filter(|v| !v.is_empty());
            Request::Metadata(song)
        }
        _ => Request::Other,
    }
}

/// Decodes `%XX` escapes and `+`; invalid UTF-8 becomes U+FFFD instead of failing.
fn percent_decode(s: &str) -> String {
    fn hex(b: u8) -> Option<u8> {
        (b as char).to_digit(16).map(|d| d as u8)
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => match (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                (Some(h), Some(l)) => {
                    out.push(h << 4 | l);
                    i += 3;
                    continue;
                }
                _ => out.push(b'%'),
            },
            b'+' => out.push(b' '),
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use std::sync::mpsc;

    #[test]
    fn decodes_percent_escapes() {
        assert_eq!(percent_decode("Radar%20U"), "Radar U");
        assert_eq!(percent_decode("Citt%c3%a0%20%26%20x%3dy"), "Città & x=y");
        assert_eq!(percent_decode("a+b"), "a b");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("bad%zz"), "bad%zz");
        assert_eq!(percent_decode("Deci%20Ground%c2"), "Deci Ground\u{FFFD}");
    }

    #[test]
    fn parses_libshout_requests() {
        let get = "GET /admin/metadata?mode=updinfo&charset=UTF-8&mount=%2flabels&song=Deci%20Ground HTTP/1.1\r\nHost: x";
        assert_eq!(
            parse_request(get),
            Request::Metadata(Some("Deci Ground".into()))
        );
        assert_eq!(
            parse_request("SOURCE /labels HTTP/1.0\r\nHost: x"),
            Request::Source
        );
        assert_eq!(parse_request("PUT /labels HTTP/1.1"), Request::Source);
        assert_eq!(
            parse_request("GET /admin/metadata?mode=updinfo&mount=%2fx HTTP/1.1"),
            Request::Metadata(None)
        );
        assert_eq!(
            parse_request("GET /admin/metadata?mode=other&song=x HTTP/1.1"),
            Request::Other
        );
        assert_eq!(
            parse_request("GET /status-json.xsl HTTP/1.1"),
            Request::Other
        );
    }

    #[test]
    fn builds_label_packets() {
        assert_eq!(label_packet("Radar U"), b"\xFF\x00\x01Radar U");
        let long = "à".repeat(150); // 300 bytes
        let p = label_packet(&long);
        assert!(p.len() <= 3 + MAX_LABEL_BYTES);
        assert!(std::str::from_utf8(&p[3..]).is_ok());
    }

    /// Replays the requests libshout 2.4.6 made in the capture on the Pi.
    #[test]
    fn handles_a_libshout_session() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let tx = tx.clone();
                std::thread::spawn(move || handle(stream.unwrap(), &tx));
            }
        });

        let request = |req: &str, body: &[u8]| {
            let mut s = TcpStream::connect(addr).unwrap();
            s.write_all(req.as_bytes()).unwrap();
            s.write_all(body).unwrap();
            let mut reply = [0u8; 15];
            s.read_exact(&mut reply).unwrap();
            assert_eq!(&reply, b"HTTP/1.0 200 OK");
            s
        };
        let source = "SOURCE /labels HTTP/1.0\r\nAuthorization: Basic c291cmNlOnByb2Jl\r\nContent-Type: audio/mpeg\r\n\r\n";
        drop(request(
            &source.replace(
                "Authorization: Basic c291cmNlOnByb2Jl\r\n",
                "Content-Length: 0\r\n",
            ),
            b"",
        ));
        let stream = request(source, &[0x55; 5000]);
        for song in ["Radar%20U", "Citt%c3%a0"] {
            let get = format!(
                "GET /admin/metadata?mode=updinfo&charset=UTF-8&mount=%2flabels&song={song} HTTP/1.1\r\nHost: x\r\n\r\n"
            );
            drop(request(&get, b""));
            drop(request(
                &get.replace(
                    "Host: x",
                    "Host: x\r\nAuthorization: Basic c291cmNlOnByb2Jl",
                ),
                b"",
            ));
        }
        drop(stream);

        let got: Vec<String> = (0..4)
            .map(|_| rx.recv_timeout(Duration::from_secs(2)).unwrap())
            .collect();
        assert_eq!(got, ["Radar U", "Radar U", "Città", "Città"]);
    }

    #[test]
    fn forwards_changes_and_repeats() {
        let rxs = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        rxs.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let dest = rxs.local_addr().unwrap().to_string();
        let (tx, rx) = mpsc::channel();
        let sck = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let fwd = std::thread::spawn(move || forward(rx, sck, dest, Duration::from_millis(300)));

        let mut buf = [0u8; 256];
        let mut recv = || {
            let n = rxs.recv(&mut buf).unwrap();
            buf[..n].to_vec()
        };
        tx.send("Radar".to_string()).unwrap();
        tx.send("Radar".to_string()).unwrap(); // libshout's duplicate: no second immediate send
        assert_eq!(recv(), label_packet("Radar"));
        assert_eq!(recv(), label_packet("Radar")); // the repeat, ~300 ms later
        tx.send("Cag Tower".to_string()).unwrap();
        assert_eq!(recv(), label_packet("Cag Tower"));
        drop(tx);
        fwd.join().unwrap();
    }
}
