//! Which of a host's addresses a new connection goes to.
//!
//! A CDN answers a name with several of its nodes, and one node can be bad while the others are
//! fine: in China, some of the nodes Apple's CDN gives out for a recovery image end every response
//! after its first mebibyte, or before its first byte, while other nodes send the whole file.
//!
//! A download whose connection broke off ([`cut_off`]) counts that against the address the
//! connection was on. The connections that follow go first to the host's addresses with the
//! fewest such counts; among equals they keep the name server's order. So downloads move off a
//! bad node to the next address in the answer.
//!
//! The addresses of one answer are one CDN's, and all of them can be bad. In China, Apple's name
//! for recovery images is an alias of one CDN's name or of another's by turns, and name servers
//! keep the one they got for up to ten minutes. So once two of its addresses are bad, connections
//! go to the other CDNs first ([`Nodes::elsewhere`]): to nodes in China only where the name server
//! gave one there itself.
//!
//! For any other host, a download fails when every address is bad. The same is true behind a
//! proxy, which picks the node itself.

use crate::progress::Reporter;
use std::cell::Cell;
use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::{Mutex, PoisonError};
use std::time::Instant;
use ureq::config::Config;
use ureq::http::Uri;
use ureq::unversioned::resolver::{ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, DefaultConnector, NextTimeout, Transport, time::Duration,
};
use ureq::{Agent, Error, Timeout};

/// Apple's name for recovery images.
pub const RECOVERY: &str = "oscdn.apple.com";
/// The CDN that [`RECOVERY`] is an alias of outside China. It has the files for any client, but is
/// slow from China.
const AKAMAI: &str = "oscdn.apple.com.edgesuite.net";
/// One of the CDNs that [`RECOVERY`] is an alias of in China. Its nodes are all there.
const QTLCDN: &str = "appledownload.qtlcdn.com";
/// The other one, whose nodes there break recovery images off. Only its addresses are of use here:
/// they show an answer that is China's.
const KINGSOFT: &str = "oscdn.apple.com.download.ks-cdn.com";

/// How long the lookup of another CDN's name may take: ureq looks the host's name up at each
/// request, so a name server that does not answer would hold every one of them up.
const LOOKUP: Duration = Duration::from_secs(5);
/// How long the addresses of another CDN's name, or that it has none, are good for.
const ASK_AGAIN_SECS: u64 = 60;

/// Each address a connection broke off on, and how many times.
static STRIKES: Mutex<Vec<(SocketAddr, u32)>> = Mutex::new(Vec::new());
/// The addresses that connections go to and that are none of the host's own: another CDN's
/// ([`Nodes::elsewhere`]).
static ELSEWHERE: Mutex<Vec<SocketAddr>> = Mutex::new(Vec::new());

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
    Agent::with_parts(
        config,
        Noting(DefaultConnector::default()),
        Nodes::new(resolver),
    )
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

/// The server refused a request (a 4xx). `None` where that was one of the host's own nodes, whose
/// word on the file is final. Another CDN's node may not have the file, or no longer: the refusal
/// counts against it, and the download goes on. Then `Some` of whether that is its first count.
pub fn refused() -> Option<bool> {
    let addr = NODE.get()?.addr;
    let elsewhere = ELSEWHERE.lock().unwrap_or_else(PoisonError::into_inner);
    elsewhere.contains(&addr).then(|| {
        strike();
        count(
            &STRIKES.lock().unwrap_or_else(PoisonError::into_inner),
            &addr,
        ) == 1
    })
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
struct Nodes<R> {
    resolver: R,
    /// The other CDNs' names asked so far: when last, and the addresses they gave, the last
    /// answer's first. An address a CDN's name gave once is that CDN's in later answers too.
    others: Mutex<HashMap<&'static str, (Instant, Vec<SocketAddr>)>>,
}

impl<R: Resolver> Nodes<R> {
    fn new(resolver: R) -> Self {
        Nodes {
            resolver,
            others: Mutex::default(),
        }
    }

    /// The addresses of the CDN `name`, for a request for `uri`: none where it does not resolve
    /// within [`LOOKUP`].
    fn of(&self, name: &'static str, uri: &Uri, config: &Config) -> Vec<SocketAddr> {
        let mut others = self.others.lock().unwrap_or_else(PoisonError::into_inner);
        let before = match others.remove(name) {
            Some((asked, nodes)) if asked.elapsed().as_secs() < ASK_AGAIN_SECS => {
                others.insert(name, (asked, nodes.clone()));
                return nodes;
            }
            known => known.map_or_else(Vec::new, |(_, nodes)| nodes),
        };
        let timeout = NextTimeout {
            after: LOOKUP,
            reason: Timeout::Resolve,
        };
        let uri = uri.to_string().replacen(RECOVERY, name, 1);
        let mut nodes = uri
            .parse()
            .ok()
            .and_then(|uri| self.resolver.resolve(&uri, config, timeout).ok())
            .map_or_else(Vec::new, |addrs| addrs.to_vec());
        for a in before {
            if !nodes.contains(&a) {
                nodes.push(a);
            }
        }
        others.insert(name, (Instant::now(), nodes.clone()));
        nodes
    }

    /// The addresses of the CDNs to go to for [`RECOVERY`] when its own `answer` is bad. A name
    /// that does not resolve adds none.
    ///
    /// Where `answer` is Akamai's there is no other CDN to go to: a network that breaks
    /// connections off outside China is no reason to go to nodes in China. An answer that shares no
    /// address with Akamai's is not China's for that: Akamai's changes every 20 s, and its name may
    /// not resolve. China's is one that shares an address with a Chinese CDN's own name, which that
    /// CDN alone gives out. In doubt the other nodes are Akamai's, which serve any client.
    fn elsewhere(&self, uri: &Uri, answer: &[SocketAddr], config: &Config) -> Vec<SocketAddr> {
        let ask = |name| self.of(name, uri, config);
        let has = |nodes: &[SocketAddr]| answer.iter().any(|a| nodes.contains(a));
        let akamai = ask(AKAMAI);
        if has(&akamai) {
            return Vec::new();
        }
        let qtlcdn = ask(QTLCDN);
        if has(&qtlcdn) || has(&ask(KINGSOFT)) {
            [qtlcdn, akamai].concat()
        } else {
            akamai
        }
    }
}

impl<R: Resolver> Resolver for Nodes<R> {
    fn resolve(
        &self,
        uri: &Uri,
        config: &Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, Error> {
        // If the name does not resolve, no node is to blame.
        NODE.set(None);
        let answer = self.resolver.resolve(uri, config, timeout)?;
        let bad = {
            let strikes = STRIKES.lock().unwrap_or_else(PoisonError::into_inner);
            answer.iter().filter(|a| count(&strikes, a) > 0).count()
        };
        let mut addrs = Vec::new();
        if uri.host() == Some(RECOVERY) && bad >= answer.len().min(2) {
            addrs = self.elsewhere(uri, &answer, config);
            let mut elsewhere = ELSEWHERE.lock().unwrap_or_else(PoisonError::into_inner);
            elsewhere.retain(|a| !answer.contains(a) && !addrs.contains(a));
            elsewhere.extend(addrs.iter().filter(|a| !answer.contains(a)));
        }
        for a in answer.iter() {
            if !addrs.contains(a) {
                addrs.push(*a);
            }
        }
        let strikes = STRIKES.lock().unwrap_or_else(PoisonError::into_inner);
        // A stable sort: equals keep their order, the other CDNs' first and then the name server's.
        addrs.sort_by_key(|a| count(&strikes, a));
        let mut sorted = self.empty();
        for a in addrs {
            // Past the most it holds are the worst ones.
            if sorted.try_push(a).is_err() {
                break;
            }
        }
        Ok(sorted)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// A name server that knows these names.
    #[derive(Debug)]
    struct Names(Vec<(&'static str, Vec<SocketAddr>)>);

    impl Resolver for Names {
        fn resolve(
            &self,
            uri: &Uri,
            _: &Config,
            _: NextTimeout,
        ) -> Result<ResolvedSocketAddrs, Error> {
            let (_, nodes) = self
                .0
                .iter()
                .find(|(name, _)| uri.host() == Some(name))
                .ok_or(Error::HostNotFound)?;
            let mut addrs = self.empty();
            for a in nodes {
                addrs.push(*a);
            }
            Ok(addrs)
        }
    }

    /// `n` addresses from `first` on. The counts are the process's, so each test has its own.
    fn nodes(first: &str, n: u8) -> Vec<SocketAddr> {
        let first: std::net::Ipv4Addr = first.parse().unwrap();
        let [a, b, c, d] = first.octets();
        (0..n).map(|i| ([a, b, c, d + i], 80).into()).collect()
    }

    fn resolve(names: &Nodes<impl Resolver>, host: &str) -> Vec<SocketAddr> {
        let uri = format!("http://{host}/x/BaseSystem.dmg").parse().unwrap();
        let timeout = NextTimeout {
            after: Duration::NotHappening,
            reason: Timeout::Resolve,
        };
        let config = Agent::config_builder().build();
        names.resolve(&uri, &config, timeout).unwrap().to_vec()
    }

    fn breaks_off(addr: SocketAddr) {
        NODE.set(Some(Node { addr, others: true }));
        strike();
    }

    #[test]
    fn goes_to_other_cdns_once_two_nodes_are_bad() {
        let (bad, china, akamai) = (
            nodes("192.0.2.10", 3),
            nodes("192.0.2.20", 1),
            nodes("192.0.2.30", 1),
        );
        let names = Nodes::new(Names(vec![
            (RECOVERY, bad.clone()),
            (KINGSOFT, bad.clone()),
            (QTLCDN, china.clone()),
            (AKAMAI, akamai.clone()),
        ]));
        assert_eq!(resolve(&names, RECOVERY), bad);
        breaks_off(bad[0]);
        assert_eq!(resolve(&names, RECOVERY), [bad[1], bad[2], bad[0]]);
        breaks_off(bad[1]);
        assert_eq!(
            resolve(&names, RECOVERY),
            [china[0], akamai[0], bad[2], bad[0], bad[1]]
        );
        breaks_off(china[0]);
        assert_eq!(
            resolve(&names, RECOVERY),
            [akamai[0], bad[2], china[0], bad[0], bad[1]]
        );
    }

    #[test]
    fn goes_to_no_node_in_china_from_outside() {
        let (china, akamai) = (nodes("192.0.2.40", 1), nodes("192.0.2.50", 2));
        let names = Nodes::new(Names(vec![
            (RECOVERY, akamai.clone()),
            (QTLCDN, china),
            (AKAMAI, vec![akamai[1], akamai[0]]),
        ]));
        breaks_off(akamai[0]);
        breaks_off(akamai[1]);
        assert_eq!(resolve(&names, RECOVERY), akamai);
    }

    #[test]
    fn goes_to_no_node_in_china_where_akamais_answer_is_not_to_be_had() {
        let (china, kingsoft) = (nodes("192.0.2.140", 1), nodes("192.0.2.141", 1));
        let (answer, now) = (nodes("192.0.2.150", 2), nodes("192.0.2.160", 2));
        let mut all = vec![
            (RECOVERY, answer.clone()),
            (KINGSOFT, kingsoft),
            (QTLCDN, china),
        ];
        breaks_off(answer[0]);
        breaks_off(answer[1]);
        // Akamai's name does not resolve.
        assert_eq!(resolve(&Nodes::new(Names(all.clone())), RECOVERY), answer);
        // Akamai's answer changed since.
        all.push((AKAMAI, now.clone()));
        let expected = [&now[..], &answer].concat();
        assert_eq!(resolve(&Nodes::new(Names(all)), RECOVERY), expected);
    }

    #[test]
    fn keeps_to_the_hosts_own_nodes_without_other_names() {
        let (china, own, bad) = (
            nodes("192.0.2.60", 1),
            nodes("192.0.2.70", 2),
            nodes("192.0.2.80", 1),
        );
        // The installer's package has a name of its own, and here Akamai's does not resolve.
        let names = Nodes::new(Names(vec![
            ("swcdn.apple.com", own.clone()),
            (RECOVERY, bad.clone()),
            (KINGSOFT, bad.clone()),
            (QTLCDN, china.clone()),
        ]));
        breaks_off(own[0]);
        breaks_off(own[1]);
        assert_eq!(resolve(&names, "swcdn.apple.com"), own);
        // An answer of one address is bad with that one.
        assert_eq!(resolve(&names, RECOVERY), bad);
        breaks_off(bad[0]);
        assert_eq!(resolve(&names, RECOVERY), [china[0], bad[0]]);
    }

    /// [`Names`], which counts the lookups that have a time limit and those that have none.
    #[derive(Debug)]
    struct Counted(Names, Arc<Mutex<[u32; 2]>>);

    impl Resolver for Counted {
        fn resolve(
            &self,
            uri: &Uri,
            config: &Config,
            timeout: NextTimeout,
        ) -> Result<ResolvedSocketAddrs, Error> {
            self.1.lock().unwrap()[usize::from(timeout.after.is_not_happening())] += 1;
            self.0.resolve(uri, config, timeout)
        }
    }

    #[test]
    fn asks_the_other_names_once_a_minute_and_not_for_long() {
        let bad = nodes("192.0.2.170", 2);
        let lookups = Arc::new(Mutex::new([0; 2]));
        // Akamai's name and Qtlcdn's do not resolve, which is no reason to ask at every request.
        let names = Names(vec![(RECOVERY, bad.clone()), (KINGSOFT, bad.clone())]);
        let names = Nodes::new(Counted(names, lookups.clone()));
        breaks_off(bad[0]);
        breaks_off(bad[1]);
        for _ in 0..3 {
            assert_eq!(resolve(&names, RECOVERY), bad);
        }
        assert_eq!(*lookups.lock().unwrap(), [3, 3]);
    }

    #[test]
    fn leaves_the_worst_out_past_sixteen() {
        let (bad, china, akamai) = (
            nodes("192.0.2.100", 14),
            nodes("192.0.2.120", 4),
            nodes("192.0.2.130", 2),
        );
        let names = Nodes::new(Names(vec![
            (RECOVERY, bad.clone()),
            (KINGSOFT, bad.clone()),
            (QTLCDN, china.clone()),
            (AKAMAI, akamai.clone()),
        ]));
        for a in &bad[..4] {
            breaks_off(*a);
        }
        let expected = [&china[..], &akamai, &bad[4..]].concat();
        assert_eq!(resolve(&names, RECOVERY), expected);
    }
}
