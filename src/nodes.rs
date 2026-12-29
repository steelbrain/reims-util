//! Which of a host's addresses a new connection goes to.
//!
//! A CDN answers a name with several of its nodes, and one node can be bad while the others are
//! fine: in China, some of the nodes Apple's CDN gives out for a recovery image end every response
//! after its first mebibyte, or before its first byte, while other nodes send the whole file.
//!
//! A download whose connection broke off ([`cut_off`]) counts that against the address the
//! connection was on. The connections that follow go first to the host's addresses with the
//! fewest such counts; among equals they keep the name server's order. So downloads move off a
//! bad node to the next address in the answer. When every address is bad, the download still
//! fails: this does not ask another name server. The same is true behind a proxy, which picks
//! the node itself.

use crate::progress::Reporter;
use std::cell::Cell;
use std::io;
use std::net::SocketAddr;
use std::sync::{Mutex, PoisonError};
use ureq::config::Config;
use ureq::http::Uri;
use ureq::unversioned::resolver::{ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, DefaultConnector, NextTimeout, Transport,
};
use ureq::{Agent, Error};

/// Each address a connection broke off on, and how many times.
static STRIKES: Mutex<Vec<(SocketAddr, u32)>> = Mutex::new(Vec::new());

#[derive(Clone, Copy, Debug)]
struct Node {
    addr: SocketAddr,
    /// Whether the host had other addresses to go to.
    others: bool,
}

thread_local! {
    /// The node of the connection this thread used last.
    static NODE: Cell<Option<Node>> = const { Cell::new(None) };
}

fn count(strikes: &[(SocketAddr, u32)], addr: &SocketAddr) -> u32 {
    strikes
        .iter()
        .find(|(a, _)| a == addr)
        .map_or(0, |&(_, n)| n)
}

/// An agent with `config` that sends new connections to the addresses `resolver` gives. The
/// addresses that fewest connections broke off on come first.
pub fn agent(config: Config, resolver: impl Resolver) -> Agent {
    Agent::with_parts(config, Noting(DefaultConnector::default()), Nodes(resolver))
}

/// The connection this thread used last broke off, failed, or sent a damaged chunk. Its address
/// goes behind the host's other addresses for the connections that follow. The first time, a note
/// says so, if the host has other addresses.
pub fn cut_off(r: &dyn Reporter) {
    if let Some(addr) = strike() {
        r.note(&format!(
            "{} broke the download off: new connections go to the host's other addresses first",
            addr.ip()
        ));
    }
}

/// [`cut_off`] without the note. Returns the address if this is its first count and the host has
/// other addresses.
pub fn strike() -> Option<SocketAddr> {
    let node = NODE.get()?;
    let mut strikes = STRIKES.lock().unwrap_or_else(PoisonError::into_inner);
    let n = match strikes.iter_mut().find(|(a, _)| *a == node.addr) {
        Some((_, n)) => {
            *n += 1;
            *n
        }
        None => {
            strikes.push((node.addr, 1));
            1
        }
    };
    (n == 1 && node.others).then_some(node.addr)
}

/// Whether a read ended because the request's time was up. A slow connection, not a bad node,
/// ends a request this way.
pub fn timed_out(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::TimedOut
        || e.get_ref()
            .and_then(|e| e.downcast_ref::<Error>())
            .is_some_and(|e| matches!(e, Error::Timeout(_)))
}

/// A resolver whose addresses come sorted by how often a connection broke off on them.
#[derive(Debug)]
struct Nodes<R>(R);

impl<R: Resolver> Resolver for Nodes<R> {
    fn resolve(
        &self,
        uri: &Uri,
        config: &Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, Error> {
        // If the name does not resolve, no node is to blame.
        NODE.set(None);
        let mut addrs = self.0.resolve(uri, config, timeout)?;
        let strikes = STRIKES.lock().unwrap_or_else(PoisonError::into_inner);
        // A stable sort: equals keep the name server's order.
        addrs.sort_by_key(|a| count(&strikes, a));
        Ok(addrs)
    }
}

/// The default connector. Each connection keeps the node it went to.
#[derive(Debug)]
struct Noting(DefaultConnector);

impl Connector for Noting {
    type Out = Noted;

    fn connect(
        &self,
        details: &ConnectionDetails,
        chained: Option<()>,
    ) -> Result<Option<Noted>, Error> {
        // The connector tries the addresses in order, so a connection is on the first one unless
        // that one was unreachable. A connection that reaches no address counts against the first.
        let node = details.addrs.first().map(|&addr| Node {
            addr,
            others: details.addrs.len() > 1,
        });
        NODE.set(node);
        Ok(self
            .0
            .connect(details, chained)?
            .map(|inner| Noted { inner, node }))
    }
}

/// A connection, which marks its node as this thread's whenever the thread uses it. A pooled
/// connection can go to another thread.
#[derive(Debug)]
struct Noted {
    inner: Box<dyn Transport>,
    node: Option<Node>,
}

impl Transport for Noted {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.inner.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), Error> {
        NODE.set(self.node);
        self.inner.transmit_output(amount, timeout)
    }

    fn maybe_await_input(&mut self, timeout: NextTimeout) -> Result<bool, Error> {
        NODE.set(self.node);
        self.inner.maybe_await_input(timeout)
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, Error> {
        NODE.set(self.node);
        self.inner.await_input(timeout)
    }

    fn is_open(&mut self) -> bool {
        self.inner.is_open()
    }

    fn is_tls(&self) -> bool {
        self.inner.is_tls()
    }
}
