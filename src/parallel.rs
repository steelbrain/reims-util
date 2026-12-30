//! The parallel path of [`http::download`]: a file whose chunklist is known, over several
//! connections at once ([`CONNECTIONS`]).
//!
//! Each connection fetches a run of chunks, a range request at a time (at most [`SEGMENT`] bytes,
//! within [`SEGMENT_BUDGET`]), checks each chunk against its SHA-256 as it completes, and writes it
//! to its place in the file. A connection whose run is done takes the second half of the longest
//! run left, at a chunk boundary; the connection that had it stops at the new end once the chunk
//! it is on completes. So every connection keeps busy to the end, and a slow one holds up no more
//! than the chunk it is fetching.
//!
//! A server or a network can refuse some of the connections and serve the others. One that gives
//! up leaves its run to the rest, down to a single connection; the download fails when the last
//! one gives up.
//!
//! A response that ends early leaves what it sent of its chunk with the connection, and the next
//! request asks for the rest of that chunk: a network that cuts every connection off before a
//! chunk's end still gets each chunk through, a piece at a time. A request that brings any byte
//! counts as no failure, as on the sequential path ([`http::MAX_FAILURES`]). A response that
//! breaks off counts against its node, as there ([`nodes`]).
//!
//! What a previous run left is checked first, chunk by chunk, wherever it is in the file (a
//! parallel download fills its file out of order), and only the chunks that fail are fetched.

use crate::http::{self, Download, Headers, SEGMENT, SEGMENT_BUDGET};
use crate::nodes;
use crate::progress::{self, Reporter};
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::fmt;
use std::fs::File;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};
use ureq::Agent;

/// How many connections a download with a chunklist starts on.
const CONNECTIONS: usize = 4;

/// The server answered a range with the whole file: the download goes on one connection.
#[derive(Debug)]
pub struct NoRanges;

impl fmt::Display for NoRanges {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the server does not answer ranges")
    }
}

impl std::error::Error for NoRanges {}

/// A connection's run: positions in [`Shared::todo`], `next` the chunk it is on and `end` the
/// first it does not fetch. A connection out of work shortens another's `end` to take the rest.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Run {
    next: usize,
    end: usize,
    /// The connection gave up: another takes the whole run.
    gone: bool,
}

/// The error of a connection that had too many failed requests in a row ([`wait`]).
#[derive(Debug)]
struct GaveUp(String);

impl fmt::Display for GaveUp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for GaveUp {}

struct Shared<'a> {
    chunks: &'a [(u32, [u8; 32])],
    /// Where each chunk starts in the file.
    offsets: Vec<u64>,
    /// The chunks still to fetch, in order.
    todo: Vec<usize>,
    runs: Mutex<Vec<Run>>,
    headers: RwLock<Headers>,
    /// Bytes in the file that passed their check.
    good: AtomicU64,
    /// Those, and what has arrived of the chunks the connections are on: what the progress shows.
    arrived: AtomicU64,
    /// The most failed requests in a row that a note told of, since bytes last arrived.
    noted: AtomicU32,
    stop: AtomicBool,
    /// The server refused the headers (401, 403): the round ends for new ones.
    refused: AtomicBool,
    /// A refusal was another CDN's node's first ([`nodes::refused`]): the next round has others.
    moved_off: AtomicBool,
    bad_chunks: AtomicU32,
    error: Mutex<Option<anyhow::Error>>,
}

impl Shared<'_> {
    fn fail(&self, e: anyhow::Error) {
        let mut slot = self.error.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.is_none() {
            *slot = Some(e);
        }
        self.stop.store(true, Ordering::SeqCst);
    }

    fn size(&self, chunk: usize) -> u64 {
        self.chunks[chunk].0 as u64
    }

    /// Connection `me` ended with `e`. One that gave up while others go on leaves them its run;
    /// anything else ends the download.
    fn ended(&self, me: usize, e: anyhow::Error, r: &dyn Reporter) {
        if e.is::<GaveUp>() {
            let mut runs = self.runs.lock().unwrap_or_else(PoisonError::into_inner);
            runs[me].gone = true;
            let left = runs.iter().filter(|run| !run.gone).count();
            drop(runs);
            if left > 0 {
                let s = if left == 1 { "" } else { "s" };
                r.note(&format!(
                    "A connection gave up: going on with {left} connection{s}"
                ));
                return;
            }
        }
        self.fail(e);
    }
}

/// Whether `buf` holds only zeros, as the parts of a file no download has reached do.
fn blank(buf: &[u8]) -> bool {
    const ZEROS: [u8; 4096] = [0; 4096];
    buf.chunks(ZEROS.len()).all(|c| c == &ZEROS[..c.len()])
}

/// Splits `count` positions into `n` runs of about the same length.
fn split(count: usize, n: usize) -> Vec<Run> {
    let n = n.clamp(1, count.max(1));
    (0..n)
        .map(|i| Run {
            next: count * i / n,
            end: count * (i + 1) / n,
            gone: false,
        })
        .collect()
}

/// Gives connection `me`, whose run is done, what a connection that gave up left, or else the
/// second half of the longest run another one has left. That connection keeps the chunk it is on,
/// so a run of one chunk is not split.
fn steal(runs: &mut [Run], me: usize) -> Option<Run> {
    if let Some(left) = runs.iter_mut().find(|r| r.gone && r.next < r.end) {
        let run = Run {
            gone: false,
            ..*left
        };
        left.end = left.next;
        runs[me] = run;
        return Some(run);
    }
    let (victim, left) = runs
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != me)
        .map(|(i, r)| (i, r.end.saturating_sub(r.next)))
        .max_by_key(|&(_, left)| left)?;
    if left < 2 {
        return None;
    }
    let v = runs[victim];
    let at = v.next + left / 2;
    runs[victim].end = at;
    runs[me] = Run {
        next: at,
        end: v.end,
        gone: false,
    };
    Some(runs[me])
}

#[cfg(unix)]
fn write_at(f: &File, buf: &[u8], at: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    f.write_all_at(buf, at)
}

#[cfg(windows)]
fn write_at(f: &File, mut buf: &[u8], mut at: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = f.seek_write(buf, at)?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        buf = &buf[n..];
        at += n as u64;
    }
    Ok(())
}

#[cfg(unix)]
fn read_at(f: &File, buf: &mut [u8], at: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    f.read_exact_at(buf, at)
}

#[cfg(windows)]
fn read_at(f: &File, mut buf: &mut [u8], mut at: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = f.seek_read(buf, at)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buf = &mut buf[n..];
        at += n as u64;
    }
    Ok(())
}

/// Downloads the chunks of `chunks` that the first `existing` bytes of `file` from `base` don't
/// already hold, into their places: the file must be at least `base` plus the chunks' total
/// long. Returns once every chunk is in and checked.
pub fn download(
    agent: &Agent,
    d: &mut Download,
    file: &File,
    base: u64,
    existing: u64,
    chunks: &[(u32, [u8; 32])],
    r: &dyn Reporter,
) -> Result<()> {
    let mut offsets = Vec::with_capacity(chunks.len());
    let mut total = 0u64;
    for (size, _) in chunks {
        offsets.push(total);
        total += *size as u64;
    }

    // What is there already, chunk by chunk.
    let mut todo = Vec::new();
    let mut good = 0u64;
    let mut buf = Vec::new();
    let mut said = false;
    for (i, (size, hash)) in chunks.iter().enumerate() {
        let size = *size as u64;
        if offsets[i] + size <= existing {
            progress::check(r)?;
            buf.resize(size as usize, 0);
            read_at(file, &mut buf, base + offsets[i])?;
            // A file has its whole length from the start, so most of an early one is blank:
            // passing over that is much faster than hashing it. (A chunk Apple made of zeros
            // only is fetched again.)
            if !blank(&buf) && Sha256::digest(&buf)[..] == hash[..] {
                if !said {
                    r.step("Checking what is already downloaded");
                    said = true;
                }
                good += size;
                r.progress(good, Some(existing.min(total)));
                continue;
            }
        }
        todo.push(i);
    }
    r.step(&d.step);
    if good > 0 && !todo.is_empty() {
        r.note(&format!(
            "Resuming: {} of {} already here",
            progress::bytes(good),
            progress::bytes(total)
        ));
    }
    if todo.is_empty() {
        r.progress(total, Some(total));
        return Ok(());
    }

    let n = CONNECTIONS.min(todo.len());
    let runs = split(todo.len(), n);
    let shared = Shared {
        chunks,
        offsets,
        todo,
        runs: Mutex::new(runs),
        // The download keeps its own: it goes on with them on one connection ([`NoRanges`]).
        headers: RwLock::new(d.headers.clone()),
        good: AtomicU64::new(good),
        arrived: AtomicU64::new(good),
        noted: AtomicU32::new(0),
        stop: AtomicBool::new(false),
        refused: AtomicBool::new(false),
        moved_off: AtomicBool::new(false),
        bad_chunks: AtomicU32::new(0),
        error: Mutex::new(None),
    };
    if n > 1 {
        r.note(&format!("Downloading on {n} connections"));
    }

    let mut refreshes = 0;
    let mut refreshed_at = good;
    let mut shown = good;
    r.progress(shown, Some(total));
    loop {
        std::thread::scope(|s| {
            for me in 0..n {
                let shared = &shared;
                let (url, ua, tries) = (&d.url, d.user_agent, d.tries);
                s.spawn(move || {
                    if let Err(e) = fetch(agent, shared, me, url, ua, tries, total, file, base, r) {
                        shared.ended(me, e, r);
                    }
                });
            }
            // Progress and cancelling, from this thread.
            let mut last = Instant::now();
            loop {
                let running = shared
                    .runs
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .iter()
                    .any(|run| run.next < run.end);
                if !running || shared.stop.load(Ordering::SeqCst) {
                    break;
                }
                if r.cancelled() {
                    shared.stop.store(true, Ordering::SeqCst);
                    break;
                }
                if last.elapsed() >= Duration::from_millis(200) {
                    // Never back, where a chunk is fetched again, nor full before the last is
                    // checked.
                    shown = shown
                        .max(shared.arrived.load(Ordering::Relaxed))
                        .min(total - 1);
                    r.progress(shown, Some(total));
                    last = Instant::now();
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let now = shared.good.load(Ordering::Relaxed);
        shared.arrived.store(now, Ordering::Relaxed);
        if now == total {
            r.progress(total, Some(total));
        }
        if let Some(e) = shared
            .error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            return Err(e);
        }
        if r.cancelled() {
            return Err(progress::Cancelled.into());
        }
        if shared.refused.swap(false, Ordering::SeqCst) {
            // Headers that ran out once chunks came with them (a token's hour is over) are no
            // refusal in a row, nor is a node's that the next round goes past.
            let moved_off = shared.moved_off.swap(false, Ordering::SeqCst);
            refreshes = match now > refreshed_at {
                true => 1,
                false => refreshes + u32::from(!moved_off),
            };
            refreshed_at = now;
            let Some(refresh) = d.refresh.as_mut() else {
                bail!("{} refused the download", d.url);
            };
            if refreshes > 3 {
                bail!("{} keeps refusing the download", d.url);
            }
            d.headers = refresh()?;
            *shared
                .headers
                .write()
                .unwrap_or_else(PoisonError::into_inner) = d.headers.clone();
            shared.stop.store(false, Ordering::SeqCst);
            // Each connection takes up its run where it left it, and one that gave up tries
            // again.
            for run in shared
                .runs
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter_mut()
            {
                run.gone = false;
            }
            continue;
        }
        break;
    }
    let runs = shared.runs.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(run) = runs.iter().find(|run| run.next < run.end) {
        bail!(
            "{}: the download stopped at chunk {} (run again to resume)",
            d.url,
            shared.todo[run.next] + 1
        );
    }
    Ok(())
}

/// One connection: fetches its run, then the runs it takes from others, until none is left. With
/// nothing to take it stays while others fetch, for the run of one that gives up.
#[allow(clippy::too_many_arguments)]
fn fetch(
    agent: &Agent,
    s: &Shared,
    me: usize,
    url: &str,
    user_agent: Option<&'static str>,
    tries: u32,
    total: u64,
    file: &File,
    base: u64,
    r: &dyn Reporter,
) -> Result<()> {
    let mut failures = 0u32;
    let mut buf = vec![0u8; 1 << 18];
    // What has arrived of the chunk at position `held` in `todo`, the one this connection is on.
    let mut chunk = Vec::new();
    let mut held: Option<usize> = None;
    'requests: loop {
        if s.stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        let run = {
            let mut runs = s.runs.lock().unwrap_or_else(PoisonError::into_inner);
            let run = runs[me];
            if run.next < run.end {
                run
            } else {
                match steal(&mut runs, me) {
                    Some(run) => run,
                    None if runs.iter().all(|run| run.next >= run.end) => return Ok(()),
                    None => {
                        drop(runs);
                        std::thread::sleep(Duration::from_millis(100));
                        continue;
                    }
                }
            }
        };
        // The chunks in a row from here, as one range of at most SEGMENT bytes.
        let first = s.todo[run.next];
        let mut last = run.next;
        let mut len = s.size(first);
        while last + 1 < run.end
            && s.todo[last + 1] == s.todo[last] + 1
            && len + s.size(s.todo[last + 1]) <= SEGMENT
        {
            last += 1;
            len += s.size(s.todo[last]);
        }
        // Where an earlier response on this chunk stopped, or its start.
        if held != Some(run.next) {
            if held.is_some() {
                s.arrived.fetch_sub(chunk.len() as u64, Ordering::Relaxed);
            }
            chunk.clear();
            held = None;
        }
        let start = s.offsets[first] + chunk.len() as u64;
        let end = s.offsets[first] + len - 1;
        let mut req = agent
            .get(url)
            .header("Range", format!("bytes={start}-{end}"));
        for (k, v) in s
            .headers
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
        {
            req = req.header(k, v);
        }
        let mut cfg = req.config().timeout_recv_body(Some(SEGMENT_BUDGET));
        if let Some(ua) = user_agent {
            cfg = cfg.user_agent(ua);
        }
        let resp = match cfg.build().call() {
            Ok(resp) => resp,
            Err(e) => {
                nodes::cut_off(r);
                wait(s, &mut failures, tries, &format!("{e}"), url, r)?;
                continue;
            }
        };
        match resp.status().as_u16() {
            206 => {
                let range = resp
                    .headers()
                    .get("content-range")
                    .and_then(|v| v.to_str().ok())
                    .and_then(http::content_range)
                    .with_context(|| format!("{url} sent a range without Content-Range"))?;
                if range.0 != start {
                    bail!("{url} sent bytes from {} when asked for {start}", range.0);
                }
                if let Some(t) = range.1
                    && t != total
                {
                    bail!("{url} is {t} long, not the expected {total}: it changed on the server");
                }
            }
            200 => return Err(NoRanges.into()),
            401 | 403 => {
                if nodes::refused() == Some(true) {
                    s.moved_off.store(true, Ordering::SeqCst);
                }
                s.refused.store(true, Ordering::SeqCst);
                s.stop.store(true, Ordering::SeqCst);
                return Ok(());
            }
            status @ (408 | 429 | 500..=599) => {
                nodes::cut_off(r);
                wait(s, &mut failures, tries, &format!("HTTP {status}"), url, r)?;
                continue;
            }
            status => match nodes::refused() {
                None => bail!("{url} answered HTTP {status}"),
                Some(true) => continue,
                Some(false) => {
                    wait(s, &mut failures, tries, &format!("HTTP {status}"), url, r)?;
                    continue;
                }
            },
        }

        let mut body = resp.into_body().into_reader();
        // Whether this response brought any byte.
        let mut received = false;
        for pos in run.next..=last {
            let c = s.todo[pos];
            let size = s.size(c) as usize;
            if held != Some(pos) {
                chunk.clear();
                held = Some(pos);
            }
            while chunk.len() < size {
                if s.stop.load(Ordering::SeqCst) || r.cancelled() {
                    return Ok(());
                }
                let want = (size - chunk.len()).min(buf.len());
                match io::Read::read(&mut body, &mut buf[..want]) {
                    Ok(0) => {
                        // Ended early: the next request goes on from where this one stopped.
                        nodes::cut_off(r);
                        if received {
                            failures = 0;
                        } else {
                            wait(s, &mut failures, tries, "the connection closed", url, r)?;
                        }
                        continue 'requests;
                    }
                    Ok(n) => {
                        chunk.extend_from_slice(&buf[..n]);
                        s.arrived.fetch_add(n as u64, Ordering::Relaxed);
                        s.noted.store(0, Ordering::Relaxed);
                        received = true;
                    }
                    Err(e) => {
                        // A request on a slow connection ends this way when its time is up.
                        if !(received && nodes::timed_out(&e)) {
                            nodes::cut_off(r);
                        }
                        if received {
                            failures = 0;
                        } else {
                            wait(s, &mut failures, tries, &format!("{e}"), url, r)?;
                        }
                        continue 'requests;
                    }
                }
            }
            // Whole: checked, then written; a damaged one is fetched again from its start.
            held = None;
            if Sha256::digest(&chunk)[..] != s.chunks[c].1[..] {
                s.arrived.fetch_sub(size as u64, Ordering::Relaxed);
                nodes::cut_off(r);
                if s.bad_chunks.fetch_add(1, Ordering::SeqCst) >= 3 {
                    bail!("{url} keeps arriving damaged");
                }
                r.note(&format!(
                    "The chunk at {} did not match its checksum: downloading it again",
                    progress::bytes(s.offsets[c])
                ));
                continue 'requests;
            }
            write_at(file, &chunk, base + s.offsets[c]).context("write the download")?;
            s.good.fetch_add(size as u64, Ordering::Relaxed);
            failures = 0;
            let mut runs = s.runs.lock().unwrap_or_else(PoisonError::into_inner);
            runs[me].next = pos + 1;
            if runs[me].next >= runs[me].end {
                // Done, or another connection took the rest of the run.
                continue 'requests;
            }
        }
    }
}

/// After a failed request: gives up past `tries` failures in a row, or waits before the next. A
/// note says so, as on the sequential path, where reims-ctl reads it to tell a computer with no
/// network; where every connection fails, the first to fail so often in a row speaks for them.
fn wait(
    s: &Shared,
    failures: &mut u32,
    tries: u32,
    why: &str,
    url: &str,
    r: &dyn Reporter,
) -> Result<()> {
    *failures += 1;
    if *failures > tries {
        return Err(GaveUp(format!(
            "{url}: {why} (gave up after {tries} tries; run again to resume)"
        ))
        .into());
    }
    let wait = Duration::from_secs((1u64 << (*failures).min(5)).min(30));
    if s.noted.fetch_max(*failures, Ordering::Relaxed) < *failures {
        r.note(&http::trying_again(why, wait));
    }
    let until = Instant::now() + wait;
    while Instant::now() < until && !s.stop.load(Ordering::SeqCst) && !r.cancelled() {
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunklist::{ChunkCheck, Chunklist, Signature};
    use crate::http::Dest;
    use crate::progress::Event;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::path::PathBuf;
    use std::sync::Arc;
    use ureq::config::Config;
    use ureq::http::Uri;
    use ureq::unversioned::resolver::{ResolvedSocketAddrs, Resolver};
    use ureq::unversioned::transport::NextTimeout;

    struct Notes(Mutex<Vec<String>>);

    impl Reporter for Notes {
        fn event(&self, e: Event) {
            if let Event::Note { message } = e {
                self.0.lock().unwrap().push(message);
            }
        }
    }

    /// A server for `data` that answers ranges, as Apple's CDN does, and misbehaves on purpose:
    /// every third response is cut off halfway, and the first response to carry chunk 2 has a
    /// byte of it wrong. Returns its URL and the bytes it sent.
    fn serve(data: Arc<Vec<u8>>, chunk: usize) -> (String, Arc<AtomicU64>) {
        serve_with(data, Some(chunk), |served, len| {
            if served.is_multiple_of(3) {
                len / 2
            } else {
                len
            }
        })
    }

    /// A server for `data` that answers ranges and sends of each response's body what `keep`
    /// says, from the number of responses so far (this one included) and the body's length. With
    /// `damage`, the first response to carry chunk 2 of chunks that size has a byte of it wrong.
    /// Returns its URL and the bytes it sent.
    fn serve_with(
        data: Arc<Vec<u8>>,
        damage: Option<usize>,
        keep: fn(u64, usize) -> usize,
    ) -> (String, Arc<AtomicU64>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/file", listener.local_addr().unwrap());
        let sent = Arc::new(AtomicU64::new(0));
        let counter = sent.clone();
        std::thread::spawn(move || {
            let mut served = 0u64;
            let mut corrupted = false;
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let (a, b) = range_asked(&stream);
                let mut body = data[a..=b].to_vec();
                if let Some(chunk) = damage
                    && !corrupted
                    && a <= 2 * chunk
                    && 2 * chunk < b
                {
                    body[2 * chunk - a] ^= 0xff;
                    corrupted = true;
                }
                served += 1;
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {a}-{b}/{}\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n",
                    data.len(),
                    body.len()
                );
                let body = &body[..keep(served, body.len())];
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(body);
                counter.fetch_add(body.len() as u64, Ordering::SeqCst);
            }
        });
        (url, sent)
    }

    /// The range a request asks for, from its headers.
    fn range_asked(stream: &TcpStream) -> (usize, usize) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut range = None;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                break;
            }
            if let Some(v) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
                let (a, b) = v.trim().split_once('-').unwrap();
                range = Some((a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap()));
            }
        }
        range.unwrap()
    }

    /// A CDN node that breaks every response off: it sends the headers of a file `len` bytes long
    /// and closes the connection before the body. Returns its address and how many requests it
    /// had.
    fn breaks_off(len: usize) -> (SocketAddr, Arc<AtomicU64>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicU64::new(0));
        let counter = requests.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let (a, b) = range_asked(&stream);
                counter.fetch_add(1, Ordering::SeqCst);
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {a}-{b}/{len}\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n",
                    b - a + 1
                );
                let _ = stream.write_all(head.as_bytes());
            }
        });
        (addr, requests)
    }

    /// Resolves every name to the same addresses, as a CDN's name to its nodes.
    #[derive(Debug)]
    struct Fixed(Vec<SocketAddr>);

    impl Resolver for Fixed {
        fn resolve(
            &self,
            _: &Uri,
            _: &Config,
            _: NextTimeout,
        ) -> Result<ResolvedSocketAddrs, ureq::Error> {
            let mut addrs = self.empty();
            for a in &self.0 {
                addrs.push(*a);
            }
            Ok(addrs)
        }
    }

    /// Resolves names as China's name servers do: a recovery image's to nodes that break every
    /// response off, which are Kingsoft's; and the other CDNs' names to nodes of theirs.
    #[derive(Debug)]
    struct China {
        kingsoft: Vec<SocketAddr>,
        qtlcdn: SocketAddr,
        akamai: SocketAddr,
    }

    impl Resolver for China {
        fn resolve(
            &self,
            uri: &Uri,
            config: &Config,
            timeout: NextTimeout,
        ) -> Result<ResolvedSocketAddrs, ureq::Error> {
            let nodes = match uri.host().unwrap() {
                "appledownload.qtlcdn.com" => vec![self.qtlcdn],
                "oscdn.apple.com.edgesuite.net" => vec![self.akamai],
                _ => self.kingsoft.clone(),
            };
            Fixed(nodes).resolve(uri, config, timeout)
        }
    }

    fn addr(url: &str) -> SocketAddr {
        let addr = url.trim_start_matches("http://");
        addr.trim_end_matches("/file").parse().unwrap()
    }

    /// An agent for a name that resolves to a node that breaks every response off, then to one
    /// that serves `data`. Returns it and how many requests the bad node had.
    fn bad_node_first(data: Arc<Vec<u8>>) -> (Agent, Arc<AtomicU64>) {
        let (bad, requests) = breaks_off(data.len());
        let (good, _) = serve_with(data, None, |_, len| len);
        let good = addr(&good);
        let config = Agent::config_builder()
            .http_status_as_error(false)
            .proxy(None)
            .build();
        (nodes::agent(config, Fixed(vec![bad, good])), requests)
    }

    /// A server that answers each request with what `answer` makes of its range's start and end
    /// and its Cookie: the status line and headers after it, and the body.
    fn answers(
        mut answer: impl FnMut(usize, usize, &str) -> (String, Vec<u8>) + Send + 'static,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/file", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let (mut range, mut cookie) = ((0, 0), String::new());
                for line in BufReader::new(stream.try_clone().unwrap()).lines() {
                    let line = line.unwrap_or_default().to_ascii_lowercase();
                    if line.is_empty() {
                        break;
                    }
                    if let Some(v) = line.strip_prefix("range: bytes=") {
                        let (a, b) = v.trim().split_once('-').unwrap();
                        range = (a.parse().unwrap(), b.parse().unwrap());
                    }
                    if let Some(v) = line.strip_prefix("cookie: ") {
                        cookie = v.trim().to_string();
                    }
                }
                let (head, body) = answer(range.0, range.1, &cookie);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {head}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(&body);
            }
        });
        url
    }

    /// A 206 of `data`'s bytes `a` to `b`.
    fn part_of(data: &[u8], a: usize, b: usize) -> (String, Vec<u8>) {
        (
            format!(
                "206 Partial Content\r\nContent-Range: bytes {a}-{b}/{}",
                data.len()
            ),
            data[a..=b].to_vec(),
        )
    }

    /// An agent that goes straight to the server, whatever proxy the machine has.
    fn direct() -> Agent {
        Agent::config_builder()
            .http_status_as_error(false)
            .proxy(None)
            .build()
            .into()
    }

    fn run(next: usize, end: usize) -> Run {
        Run {
            next,
            end,
            gone: false,
        }
    }

    fn fixture(chunks: usize, chunk: usize) -> (Arc<Vec<u8>>, Chunklist) {
        let data: Vec<u8> = (0..chunks * chunk)
            .map(|i| (i * 7 + i / 251) as u8)
            .collect();
        let list = data
            .chunks(chunk)
            .map(|c| (c.len() as u32, Sha256::digest(c).into()))
            .collect();
        (
            Arc::new(data),
            Chunklist {
                chunks: list,
                signature: Signature::Digest,
            },
        )
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("reims-util-parallel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(name)
    }

    #[test]
    fn downloads_over_connections_through_cuts_and_a_damaged_chunk() {
        let chunk = 64 << 10;
        let (data, list) = fixture(40, chunk);
        let (url, _) = serve(data.clone(), chunk);
        let dest = temp("whole.bin");
        let _ = std::fs::remove_file(&dest);
        let notes = Notes(Mutex::new(Vec::new()));
        let mut d = Download::new(&url, "test".into());
        d.size = Some(data.len() as u64);
        let mut check = ChunkCheck::new(list);
        http::download(&direct(), d, Dest::File(&dest), &mut check, &notes).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), *data);
        let notes = notes.0.lock().unwrap();
        assert!(
            notes
                .iter()
                .any(|n| n.contains("did not match its checksum")),
            "{notes:?}"
        );
        assert!(
            notes.iter().any(|n| n.starts_with("Downloading on ")),
            "{notes:?}"
        );
    }

    #[test]
    fn resumes_with_only_the_chunks_that_are_missing() {
        let chunk = 64 << 10;
        let (data, list) = fixture(24, chunk);
        let (url, sent) = serve(data.clone(), 1000);
        let dest = temp("resume.bin");
        let _ = std::fs::remove_file(&dest);
        // A previous run's part file: every other chunk in place, the rest zeros.
        let mut part = vec![0u8; data.len()];
        for i in (0..24).step_by(2) {
            part[i * chunk..(i + 1) * chunk].copy_from_slice(&data[i * chunk..(i + 1) * chunk]);
        }
        std::fs::write(http::part_path(&dest), &part).unwrap();
        let notes = Notes(Mutex::new(Vec::new()));
        let mut d = Download::new(&url, "test".into());
        d.size = Some(data.len() as u64);
        let mut check = ChunkCheck::new(list);
        http::download(&direct(), d, Dest::File(&dest), &mut check, &notes).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), *data);
        // The missing half, plus what the cut responses wasted: never the chunks already there.
        let sent = sent.load(Ordering::SeqCst);
        assert!(
            sent < data.len() as u64 * 3 / 4,
            "sent {sent} of {}",
            data.len()
        );
    }

    #[test]
    fn fills_its_place_in_an_image_and_nothing_else() {
        let chunk = 64 << 10;
        let (data, list) = fixture(8, chunk);
        let (url, sent) = serve_with(data.clone(), None, |_, len| len);
        let path = temp("image.bin");
        // An earlier run put two chunks in the place; what lies around it is another's.
        let (before, after) = (vec![7u8; 5000], vec![9u8; 3000]);
        let mut place = vec![0u8; data.len()];
        for i in [1, 6] {
            place[i * chunk..(i + 1) * chunk].copy_from_slice(&data[i * chunk..(i + 1) * chunk]);
        }
        std::fs::write(&path, [&before[..], &place, &after].concat()).unwrap();
        let mut file = File::options().read(true).write(true).open(&path).unwrap();
        let mut check = ChunkCheck::new(list);
        let notes = Notes(Mutex::new(Vec::new()));
        let dest = Dest::Region {
            file: &mut file,
            offset: before.len() as u64,
            len: data.len() as u64,
        };
        let d = Download::new(&url, "test".into());
        http::download(&direct(), d, dest, &mut check, &notes).unwrap();
        assert!(std::fs::read(&path).unwrap() == [&before[..], &data, &after].concat());
        let sent = sent.load(Ordering::SeqCst);
        assert!(sent <= 7 * chunk as u64, "sent {sent}");
    }

    #[test]
    fn goes_on_inside_a_chunk_when_every_response_is_cut_short() {
        // Every response ends after 20 KiB, under a third of a chunk: a connection that began
        // each chunk again would never get one whole.
        let chunk = 64 << 10;
        let (data, list) = fixture(12, chunk);
        let (url, sent) = serve_with(data.clone(), None, |_, len| len.min(20 << 10));
        let dest = temp("cut.bin");
        let _ = std::fs::remove_file(&dest);
        let notes = Notes(Mutex::new(Vec::new()));
        let mut d = Download::new(&url, "test".into());
        d.size = Some(data.len() as u64);
        let mut check = ChunkCheck::new(list);
        http::download(&direct(), d, Dest::File(&dest), &mut check, &notes).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), *data);
        // What each cut response sent is kept: only what a connection was sending when another
        // took the rest of its run is sent again.
        let sent = sent.load(Ordering::SeqCst);
        assert!(
            sent < data.len() as u64 * 3 / 2,
            "sent {sent} of {}",
            data.len()
        );
    }

    #[test]
    fn moves_off_a_node_that_breaks_every_response_off() {
        let chunk = 64 << 10;
        let (data, list) = fixture(16, chunk);
        let (agent, bad) = bad_node_first(data.clone());
        let dest = temp("nodes.bin");
        let _ = std::fs::remove_file(&dest);
        let notes = Notes(Mutex::new(Vec::new()));
        let mut d = Download::new("http://cdn.invalid/file", "test".into());
        d.size = Some(data.len() as u64);
        let mut check = ChunkCheck::new(list);
        http::download(&agent, d, Dest::File(&dest), &mut check, &notes).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), *data);
        // Each connection's first request can go to the bad node before one has broken off
        // there; none after.
        let bad = bad.load(Ordering::SeqCst);
        assert!((1..=4).contains(&bad), "{bad} requests to the bad node");
        let notes = notes.0.lock().unwrap();
        assert!(
            notes.iter().any(|n| n.contains("broke the download off")),
            "{notes:?}"
        );
    }

    /// Two of Kingsoft's nodes break off, Qtlcdn's refuses the file with `status`, as it would
    /// once Apple left that CDN, and Akamai's serves it: the download goes on there, checked or on
    /// one connection.
    fn goes_past_a_cdn_that_refuses(status: &'static str) {
        let (data, list) = fixture(16, 64 << 10);
        let (bad, refusals) = (breaks_off(data.len()).0, Arc::new(AtomicU64::new(0)));
        for checked in [true, false] {
            let asked = refusals.clone();
            asked.store(0, Ordering::SeqCst);
            let refuses = answers(move |_, _, _| {
                asked.fetch_add(1, Ordering::SeqCst);
                (status.into(), Vec::new())
            });
            let names = China {
                kingsoft: vec![bad, breaks_off(data.len()).0],
                qtlcdn: addr(&refuses),
                akamai: addr(&serve_with(data.clone(), None, |_, len| len).0),
            };
            let config = Agent::config_builder()
                .http_status_as_error(false)
                .proxy(None)
                .build();
            let dest = temp(&format!("refuses-{checked}-{}.bin", &status[..3]));
            let _ = std::fs::remove_file(&dest);
            let mut refresh = || -> Result<Headers> { Ok(Vec::new()) };
            let mut d = Download::new(&format!("http://{}/file", nodes::RECOVERY), "test".into());
            d.size = Some(data.len() as u64);
            d.refresh = Some(&mut refresh);
            let agent = nodes::agent(config, names);
            let notes = Notes(Mutex::new(Vec::new()));
            let check: &mut dyn http::Check = match checked {
                true => &mut ChunkCheck::new(list.clone()),
                false => &mut http::NoCheck,
            };
            http::download(&agent, d, Dest::File(&dest), check, &notes).unwrap();
            assert_eq!(std::fs::read(&dest).unwrap(), *data);
            // Each connection can have asked before one was refused; none asks again.
            let refusals = refusals.load(Ordering::SeqCst);
            assert!((1..=4).contains(&refusals), "{refusals} refusals");
        }
    }

    #[test]
    fn goes_past_a_cdn_that_no_longer_has_the_file() {
        goes_past_a_cdn_that_refuses("404 Not Found");
    }

    #[test]
    fn goes_past_a_cdn_that_refuses_the_token() {
        goes_past_a_cdn_that_refuses("403 Forbidden");
    }

    #[test]
    fn moves_off_a_node_on_one_connection() {
        let (data, _) = fixture(8, 64 << 10);
        let (agent, bad) = bad_node_first(data.clone());
        let dest = temp("nodes-one.bin");
        let _ = std::fs::remove_file(&dest);
        let notes = Notes(Mutex::new(Vec::new()));
        let mut d = Download::new("http://cdn.invalid/file", "test".into());
        d.size = Some(data.len() as u64);
        http::download(&agent, d, Dest::File(&dest), &mut http::NoCheck, &notes).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), *data);
        assert_eq!(bad.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn goes_on_with_the_connections_the_server_serves() {
        let chunk = 64 << 10;
        let (data, list) = fixture(16, chunk);
        let all = data.clone();
        // The second to fourth connections begin at chunks 4, 8 and 12: each is refused twice,
        // which is as often as this download asks.
        let mut refused = [0; 16];
        let url = answers(move |a, b, _| {
            let c = a / chunk;
            if [4, 8, 12].contains(&c) && a % chunk == 0 && refused[c] < 2 {
                refused[c] += 1;
                return ("503 Service Unavailable".into(), Vec::new());
            }
            part_of(&all, a, b)
        });
        let dest = temp("refused.bin");
        let _ = std::fs::remove_file(&dest);
        let notes = Notes(Mutex::new(Vec::new()));
        let mut d = Download::new(&url, "test".into());
        d.tries = 1;
        let mut check = ChunkCheck::new(list);
        http::download(&direct(), d, Dest::File(&dest), &mut check, &notes).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), *data);
        let notes = notes.0.lock().unwrap();
        for left in ["3 connections", "2 connections", "1 connection"] {
            let note = format!("A connection gave up: going on with {left}");
            assert!(notes.contains(&note), "{notes:?}");
        }
    }

    #[test]
    fn fails_once_every_connection_gave_up() {
        let (data, list) = fixture(16, 64 << 10);
        let url = answers(|_, _, _| ("503 Service Unavailable".into(), Vec::new()));
        let dest = temp("none.bin");
        let _ = std::fs::remove_file(&dest);
        let mut d = Download::new(&url, "test".into());
        d.size = Some(data.len() as u64);
        d.tries = 1;
        let mut check = ChunkCheck::new(list);
        let notes = Notes(Mutex::new(Vec::new()));
        let e = http::download(&direct(), d, Dest::File(&dest), &mut check, &notes).unwrap_err();
        assert!(
            e.to_string()
                .contains("HTTP 503 (gave up after 1 tries; run again to resume)"),
            "{e:#}"
        );
        assert!(!dest.exists());
        // Told once, not by each connection, in the words reims-ctl looks for.
        let notes = notes.0.lock().unwrap();
        let again: Vec<_> = notes.iter().filter(|n| n.contains("again in")).collect();
        assert_eq!(again, ["HTTP 503: trying again in 2 s"], "{notes:?}");
    }

    #[test]
    fn a_server_without_ranges_gets_the_headers_on_one_connection() {
        let (data, list) = fixture(8, 64 << 10);
        let all = data.clone();
        let url = answers(move |_, _, cookie| {
            if cookie == "assettoken=x" {
                ("200 OK".into(), all.to_vec())
            } else {
                ("403 Forbidden".into(), Vec::new())
            }
        });
        let dest = temp("whole-file.bin");
        let _ = std::fs::remove_file(&dest);
        let mut d = Download::new(&url, "test".into());
        d.headers = vec![("Cookie".into(), "AssetToken=x".into())];
        let mut check = ChunkCheck::new(list);
        let notes = Notes(Mutex::new(Vec::new()));
        http::download(&direct(), d, Dest::File(&dest), &mut check, &notes).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), *data);
        let notes = notes.0.lock().unwrap();
        assert!(
            notes
                .iter()
                .any(|n| n.contains("downloading on one connection")),
            "{notes:?}"
        );
    }

    #[test]
    fn renews_headers_as_often_as_they_run_out() {
        // Each token brings one chunk; the first three refusals in a row with nothing between
        // them would end the download.
        let chunk = 64 << 10;
        let (data, list) = fixture(8, chunk);
        let all = data.clone();
        let mut used = std::collections::HashSet::new();
        let url = answers(move |a, b, cookie| {
            if !used.insert(cookie.to_string()) {
                // Late, so that the chunk before it is in.
                std::thread::sleep(Duration::from_millis(200));
                return ("403 Forbidden".into(), Vec::new());
            }
            part_of(&all, a, b.min(a + chunk - 1))
        });
        let dest = temp("tokens.bin");
        let _ = std::fs::remove_file(&dest);
        let mut n = 0;
        let mut refresh = || -> Result<Headers> {
            n += 1;
            Ok(vec![("Cookie".into(), format!("t={n}"))])
        };
        let mut d = Download::new(&url, "test".into());
        d.headers = vec![("Cookie".into(), "t=0".into())];
        d.refresh = Some(&mut refresh);
        let mut check = ChunkCheck::new(list);
        let notes = Notes(Mutex::new(Vec::new()));
        http::download(&direct(), d, Dest::File(&dest), &mut check, &notes).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), *data);
        assert!(n > 3, "{n} renewals");
    }

    #[test]
    fn a_chunk_of_zeros_is_blank() {
        for len in [0, 1, 4095, 4096, 4097, 10_000] {
            let mut b = vec![0u8; len];
            assert!(blank(&b), "{len}");
            if let Some(last) = b.last_mut() {
                *last = 1;
                assert!(!blank(&b), "{len}");
            }
        }
    }

    #[test]
    fn splits_evenly() {
        assert_eq!(
            split(10, 4),
            vec![run(0, 2), run(2, 5), run(5, 7), run(7, 10)]
        );
        assert_eq!(split(2, 4), vec![run(0, 1), run(1, 2)]);
    }

    #[test]
    fn steals_the_second_half_of_the_longest_run() {
        let mut runs = vec![run(3, 3), run(4, 10), run(12, 14)];
        assert_eq!(steal(&mut runs, 0), Some(run(7, 10)));
        assert_eq!(runs[1], run(4, 7));
        // What a connection that gave up left goes first, and whole.
        let mut runs = vec![run(3, 3), run(4, 10), run(12, 13)];
        runs[2].gone = true;
        assert_eq!(steal(&mut runs, 0), Some(run(12, 13)));
        assert_eq!((runs[0], runs[2].next, runs[2].end), (run(12, 13), 12, 12));
        assert_eq!(steal(&mut runs, 0), Some(run(7, 10)));
        // The chunk a connection is on stays with it.
        let mut runs = vec![run(0, 0), run(5, 6)];
        assert_eq!(steal(&mut runs, 0), None);
    }
}
