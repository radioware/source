/*
 * Radioware Source
 * Copyright (C) 2026 Stefano Lande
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

//! Scan labels from rtl_airband: a fake Icecast server for a second rtl_airband `icecast` output
//! with `send_scan_freq_tags = true`. The MP3 is discarded; the `song` metadata is the label.
//!
//! libshout 2.4.6 (captured on the source Pi) sends `SOURCE /<mount>` twice (probe, then with
//! auth and the MP3 body) and, per update, `GET /admin/metadata?mode=updinfo&...&song=<label>`
//! twice (without, then with auth). A bare `200 OK` satisfies all of them.

use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::Duration;
use tracing::{debug, info, warn};

/// `FF 00 01 <UTF-8 label>`. `FF 00` is an Opus code-3 packet with 0 frames, which RFC 6716
/// forbids, so it never collides with audio.
pub(crate) fn label_packet(label: &str) -> Vec<u8> {
    [&[0xFF, 0x00, 0x01], label.as_bytes()].concat()
}

pub(crate) fn listen(listener: TcpListener, labels: Sender<String>) {
    for stream in listener.incoming().flatten() {
        let labels = labels.clone();
        std::thread::spawn(move || {
            if let Err(e) = handle(stream, &labels) {
                debug!("Label connection ended: {}", e);
            }
        });
    }
}

/// Sends the label when it changes and every `repeat` after, so late joiners get it too:
/// rtl_airband only tags when the squelch opens on a new frequency.
pub(crate) fn forward(
    labels: Receiver<String>,
    sck: UdpSocket,
    output_host: String,
    repeat: Duration,
) {
    let mut current: Option<String> = None;
    loop {
        match labels.recv_timeout(repeat) {
            // libshout sends every update twice.
            Ok(label) if current.as_ref() == Some(&label) => continue,
            Ok(label) => {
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

/// Reads the request head, reports the label if any, answers 200 and then discards everything
/// (the MP3 body on the `SOURCE` connection) until the client closes.
fn handle(mut stream: TcpStream, labels: &Sender<String>) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 8192 || stream.read(&mut byte)? == 0 {
            return Err(ErrorKind::InvalidData.into());
        }
        head.push(byte[0]);
    }
    if let Some(song) = song(&String::from_utf8_lossy(&head)) {
        let _ = labels.send(song);
    }
    stream.write_all(b"HTTP/1.0 200 OK\r\n\r\n")?;
    stream.set_read_timeout(None)?;
    std::io::copy(&mut stream, &mut std::io::sink())?;
    Ok(())
}

fn song(head: &str) -> Option<String> {
    let query = head
        .strip_prefix("GET /admin/metadata?")?
        .split(' ')
        .next()?;
    let raw = query.split('&').find_map(|p| p.strip_prefix("song="))?;
    Some(percent_decode(raw).trim().to_string()).filter(|s| !s.is_empty())
}

/// Invalid UTF-8 becomes U+FFFD rather than dropping the label.
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = b
            .get(i + 1..i + 3)
            .filter(|h| h.iter().all(u8::is_ascii_hexdigit))
            .and_then(|h| std::str::from_utf8(h).ok());
        match (b[i], hex.and_then(|h| u8::from_str_radix(h, 16).ok())) {
            (b'%', Some(v)) => {
                out.push(v);
                i += 3;
                continue;
            }
            (b'+', _) => out.push(b' '),
            (c, _) => out.push(c),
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
    fn decodes_labels() {
        let get = |s: &str| {
            song(&format!(
                "GET /admin/metadata?mode=updinfo&mount=%2fx&song={s} HTTP/1.1\r\n\r\n"
            ))
        };
        assert_eq!(get("Radar%20U").as_deref(), Some("Radar U"));
        assert_eq!(
            get("Citt%c3%a0%20%26%20x%3dy").as_deref(),
            Some("Città & x=y")
        );
        assert_eq!(get("100%").as_deref(), Some("100%"));
        assert_eq!(get("a%+1b").as_deref(), Some("a% 1b"));
        assert_eq!(
            get("Deci%20Ground%c2").as_deref(),
            Some("Deci Ground\u{FFFD}")
        );
        assert_eq!(get(""), None);
        assert_eq!(song("SOURCE /labels HTTP/1.0\r\n\r\n"), None);
    }

    /// Replays the requests libshout 2.4.6 made in the capture on the Pi.
    #[test]
    fn handles_a_libshout_session() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || listen(listener, tx));

        let request = |req: &str, body: &[u8]| {
            let mut s = TcpStream::connect(addr).unwrap();
            s.write_all(req.as_bytes()).unwrap();
            s.write_all(body).unwrap();
            let mut reply = [0u8; 15];
            s.read_exact(&mut reply).unwrap();
            assert_eq!(&reply, b"HTTP/1.0 200 OK");
            s
        };
        drop(request(
            "SOURCE /labels HTTP/1.0\r\nContent-Length: 0\r\n\r\n",
            b"",
        ));
        let stream = request(
            "SOURCE /labels HTTP/1.0\r\nAuthorization: Basic eDp5\r\n\r\n",
            &[0x55; 5000],
        );
        for song in ["Radar%20U", "Citt%c3%a0"] {
            let get = format!(
                "GET /admin/metadata?mode=updinfo&charset=UTF-8&mount=%2flabels&song={song} HTTP/1.1\r\n"
            );
            drop(request(&format!("{get}\r\n"), b""));
            drop(request(
                &format!("{get}Authorization: Basic eDp5\r\n\r\n"),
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
        tx.send("Radar".into()).unwrap();
        tx.send("Radar".into()).unwrap(); // the duplicate: no second immediate send
        assert_eq!(recv(), b"\xFF\x00\x01Radar");
        assert_eq!(recv(), b"\xFF\x00\x01Radar"); // the repeat
        tx.send("Cag Tower".into()).unwrap();
        assert_eq!(recv(), b"\xFF\x00\x01Cag Tower");
        drop(tx);
        fwd.join().unwrap();
    }
}
