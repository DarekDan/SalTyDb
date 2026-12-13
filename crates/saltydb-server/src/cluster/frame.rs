//! Framing: messages written and read as length-prefixed CBOR, the handshake that proves the cluster secret, and waiting for a reply.

use super::*;

pub(super) fn io_err(e: impl std::fmt::Display) -> Error {
    Error::Cluster { sent: true, message: e.to_string() }
}

impl Msg {
    /// The message's name (what a node is asked for).
    pub(super) fn kind(&self) -> String {
        // The first word of the message as it is written for debugging,
        // and no more of it (a message carries cells by the million).
        struct Word(String);
        impl std::fmt::Write for Word {
            fn write_str(&mut self, s: &str) -> std::fmt::Result {
                for c in s.chars() {
                    if !c.is_alphanumeric() {
                        return Err(std::fmt::Error);
                    }
                    self.0.push(c);
                }
                Ok(())
            }
        }
        let mut word = Word(String::new());
        let _ = std::fmt::write(&mut word, format_args!("{self:?}"));
        word.0
    }
}

/// Messages up to this size are written out whole before they are sent
/// (one write); a larger one is sent as it is written out.
pub(super) const WHOLE_FRAME: usize = 1 << 20;

/// Bytes kept until there are more than `max`.
struct Capped(Vec<u8>, usize);

impl Write for Capped {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.0.len() + buf.len() > self.1 {
            return Err(std::io::Error::other(Capped::FULL));
        }
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Capped {
    const FULL: &str = "longer than a whole frame";
}

/// Counts bytes written.
struct Counted(usize);

impl Write for Counted {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Writes a message as a frame. One of up to [`WHOLE_FRAME`] bytes is
/// written out and sent whole; a larger one (cells of a query, a page of a
/// cube) is written out twice, once to count its bytes for the frame's
/// length and once onto the connection as it goes, so that it is never
/// held as bytes beside itself.
pub(super) fn write_msg(s: &mut Wire, msg: &Msg) -> Result<()> {
    write_frame(s, msg, WHOLE_FRAME)
}

pub(super) fn write_frame<T: Serialize, W: Write>(s: &mut W, msg: &T, whole: usize) -> Result<()> {
    let mut buf = Capped(vec![0u8; 4], whole.saturating_add(4));
    match ciborium::into_writer(msg, &mut buf) {
        Ok(()) => {
            let len = u32::try_from(buf.0.len() - 4).map_err(|_| io_err("message too large"))?;
            buf.0[..4].copy_from_slice(&len.to_le_bytes());
            s.write_all(&buf.0).map_err(io_err)?;
            return s.flush().map_err(io_err);
        }
        Err(ciborium::ser::Error::Io(e)) if e.to_string() == Capped::FULL => {}
        Err(e) => return Err(io_err(e)),
    }
    drop(buf);
    let mut counted = Counted(0);
    ciborium::into_writer(msg, &mut counted).map_err(io_err)?;
    let len = u32::try_from(counted.0)
        .ok()
        .filter(|l| *l as usize <= MAX_FRAME)
        .ok_or_else(|| io_err("message too large"))?;
    let mut out = std::io::BufWriter::with_capacity(64 << 10, Passed { inner: s, written: 0 });
    out.write_all(&len.to_le_bytes()).map_err(io_err)?;
    ciborium::into_writer(msg, &mut out).map_err(io_err)?;
    out.flush().map_err(io_err)?;
    let written = out.get_ref().written;
    if written != counted.0 + 4 {
        // (The connection is out of step now: the caller drops it.)
        return Err(io_err("a message was written out at another length than counted"));
    }
    Ok(())
}

/// A writer that counts what it passes on.
struct Passed<'a, W> {
    inner: &'a mut W,
    written: usize,
}

impl<W: Write> Write for Passed<'_, W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.written += n;
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

pub(super) fn read_frame_body(s: &mut Wire, len_bytes: [u8; 4]) -> Result<Msg> {
    read_frame_within(s, len_bytes, MAX_FRAME)
}

/// The largest message of a connection's handshake (a node id, a nonce, a
/// proof). Before the peer has shown the secret it gets no more memory.
pub(super) const MAX_HELLO: usize = 64 << 10;

/// The whole handshake of a connection that reached this node, however
/// slowly its bytes come.
pub(super) const HANDSHAKE_DEADLINE: Duration = Duration::from_secs(5);

/// Connections that have not shown the secret yet, at once: the ones
/// beyond are closed as they arrive (each holds a thread).
pub(super) const MAX_HANDSHAKES: usize = 64;

/// Proof of the secret over both nonces and the connecting node's name:
/// `role` tells the two proofs apart, so that neither can stand for the
/// other.
pub(super) fn proof(secret: &str, role: &[u8], node: &str, first: &[u8], second: &[u8]) -> ring::hmac::Tag {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret.as_bytes());
    let mut ctx = ring::hmac::Context::with_key(&key);
    for part in [role, node.as_bytes(), first, second] {
        ctx.update(&(part.len() as u64).to_le_bytes());
        ctx.update(part);
    }
    ctx.sign()
}

pub(super) fn proven(secret: &str, role: &[u8], node: &str, first: &[u8], second: &[u8], mac: &[u8]) -> bool {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret.as_bytes());
    let mut msg = Vec::new();
    for part in [role, node.as_bytes(), first, second] {
        msg.extend_from_slice(&(part.len() as u64).to_le_bytes());
        msg.extend_from_slice(part);
    }
    ring::hmac::verify(&key, &msg, mac).is_ok()
}

pub(super) const SERVER_ROLE: &[u8] = b"saltydb peer: the node reached";
pub(super) const CLIENT_ROLE: &[u8] = b"saltydb peer: the node connecting";

pub(super) fn nonce() -> Result<Vec<u8>> {
    use ring::rand::SecureRandom;
    let mut n = vec![0u8; 32];
    ring::rand::SystemRandom::new().fill(&mut n).map_err(|_| io_err("no random numbers"))?;
    Ok(n)
}

/// One message, which must arrive whole by `deadline`.
pub(super) fn read_msg_by(s: &mut Wire, deadline: Instant, max: usize) -> Result<Msg> {
    let mut read = |buf: &mut [u8]| -> Result<()> {
        let mut at = 0;
        while at < buf.len() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io_err("the handshake took too long"));
            }
            s.set_read_timeout(Some(left)).map_err(io_err)?;
            match s.read(&mut buf[at..]) {
                Ok(0) => return Err(io_err("the connection closed")),
                Ok(n) => at += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(io_err(e)),
            }
        }
        Ok(())
    };
    let mut len = [0u8; 4];
    read(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > max {
        return Err(io_err("frame too large"));
    }
    let mut buf = vec![0u8; len];
    read(&mut buf)?;
    ciborium::from_reader(&buf[..]).map_err(io_err)
}

/// The node's side of the handshake of a connection that reached it:
/// whether the peer showed that it knows the secret.
pub(super) fn admit(s: &mut Wire, cluster: &Cluster, deadline: Instant) -> bool {
    let refuse = |s: &mut Wire| {
        let _ = write_msg(s, &Msg::Error((&Error::Config("peer authentication failed".into())).into()));
        false
    };
    let member = |node: &str| cluster.config.node(node).is_some() || cluster.membership.read().id_of(node).is_some();
    let secret = &cluster.config.secret;
    match read_msg_by(s, deadline, MAX_HELLO) {
        // (Over TLS, a member whose certificate names it.)
        Ok(Msg::Greet { node, nonce: theirs }) if member(&node) && theirs.len() == 32 && s.names(&node) => {
            let Ok(ours) = nonce() else { return false };
            let mac = proof(secret, SERVER_ROLE, &node, &theirs, &ours).as_ref().to_vec();
            if write_msg(s, &Msg::Prove { nonce: ours.clone(), mac }).is_err() {
                return false;
            }
            match read_msg_by(s, deadline, MAX_HELLO) {
                Ok(Msg::Proof { mac }) if proven(secret, CLIENT_ROLE, &node, &ours, &theirs, &mac) => {
                    write_msg(s, &Msg::Ok).is_ok()
                }
                Ok(_) => refuse(s),
                Err(_) => false,
            }
        }
        Ok(_) => refuse(s),
        Err(_) => false,
    }
}

/// The connecting side of the handshake: the reached node proves that it
/// knows the secret before this one proves it in turn, so a node that is
/// asked to connect to an address of anyone's choosing (`AddNode`) hands
/// nothing of the secret to whoever answers there.
pub(super) fn introduce(s: &mut Wire, config: &ClusterConfig) -> std::result::Result<(), Introduced> {
    use Introduced::{Refused, Silent};
    let answer = |s: &mut Wire| read_msg(s).map_err(Silent);
    let refused = |m: Msg| match m {
        Msg::Error(e) => Refused(e.into()),
        other => Refused(io_err(format!("unexpected handshake reply {other:?}"))),
    };
    let ours = nonce().map_err(Refused)?;
    write_msg(s, &Msg::Greet { node: config.node_id.clone(), nonce: ours.clone() }).map_err(Silent)?;
    let theirs = match answer(s)? {
        Msg::Prove { nonce, mac } if proven(&config.secret, SERVER_ROLE, &config.node_id, &ours, &nonce, &mac) => nonce,
        Msg::Prove { .. } => return Err(Refused(io_err("the node does not know the cluster's secret"))),
        other => return Err(refused(other)),
    };
    let mac = proof(&config.secret, CLIENT_ROLE, &config.node_id, &theirs, &ours).as_ref().to_vec();
    write_msg(s, &Msg::Proof { mac }).map_err(Silent)?;
    match answer(s)? {
        Msg::Ok => Ok(()),
        other => Err(refused(other)),
    }
}

/// How a handshake this node began failed.
pub(super) enum Introduced {
    /// The node did not answer (in time): it is taken to be down.
    Silent(Error),
    /// It answered, and not as a member of this cluster does.
    Refused(Error),
}

pub(super) fn read_frame_within(s: &mut Wire, len_bytes: [u8; 4], max: usize) -> Result<Msg> {
    let len = u32::from_le_bytes(len_bytes) as usize;
    if len > max {
        return Err(io_err("frame too large"));
    }
    // (A read timeout on the connection, as on a handshake, fails the read
    // as it did when the frame was read whole: a peer that stops halfway
    // through a frame does not hold the thread for good.)
    decode_frame(s, len, || Some(io_err("the connection timed out in the middle of a frame")))
}

/// A frame's body as it arrives, and no further than its length: a
/// message is decoded from the connection, not from a copy of its bytes.
/// While nothing arrives `give_up` is asked whether to go on (with a read
/// timeout on the connection).
struct Body<'a, R, G> {
    s: &'a mut R,
    left: usize,
    give_up: G,
    /// Why `give_up` stopped the read.
    gave_up: Option<Error>,
}

impl<R: Read, G: FnMut() -> Option<Error>> Read for Body<'_, R, G> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.left == 0 || buf.is_empty() {
            return Ok(0);
        }
        let n = buf.len().min(self.left);
        loop {
            match self.s.read(&mut buf[..n]) {
                Ok(0) => return Err(std::io::Error::new(ErrorKind::UnexpectedEof, "connection closed")),
                Ok(k) => {
                    self.left -= k;
                    return Ok(k);
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    if let Some(stop) = (self.give_up)() {
                        self.gave_up = Some(stop);
                        return Err(std::io::Error::other("gave up"));
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }
}

/// Decodes a message of `len` bytes from the connection as they arrive.
/// It must take the whole frame: a message that ends early, or does not
/// decode, fails the read (and the caller drops the connection, which is
/// out of step with the frames).
pub(super) fn decode_frame<R: Read, T: serde::de::DeserializeOwned>(
    s: &mut R,
    len: usize,
    give_up: impl FnMut() -> Option<Error>,
) -> Result<T> {
    let body = Body { s, left: len, give_up, gave_up: None };
    let mut r = std::io::BufReader::with_capacity(len.clamp(1, 64 << 10), body);
    let decoded = ciborium::from_reader(&mut r);
    let rest = r.buffer().len();
    let body = r.into_inner();
    if let Some(e) = body.gave_up {
        return Err(e);
    }
    let msg = decoded.map_err(io_err)?;
    if rest != 0 || body.left != 0 {
        return Err(io_err("a frame longer than its message"));
    }
    Ok(msg)
}

pub(super) fn read_msg(s: &mut Wire) -> Result<Msg> {
    let mut len = [0u8; 4];
    s.read_exact(&mut len).map_err(io_err)?;
    read_frame_body(s, len)
}

/// A request that did not reach the node (no connection, or the connection
/// broke while the request was written): sending it again cannot apply it
/// twice.
pub(super) fn unsent(e: Error) -> Error {
    match e {
        Error::Cluster { message, .. } => Error::Cluster { sent: false, message },
        other => other,
    }
}

pub(super) fn is_unsent(e: &Error) -> bool {
    matches!(e, Error::Cluster { sent: false, .. })
}

/// How long a reply is waited for.
#[derive(Clone, Copy)]
pub(super) enum Wait<'a> {
    /// This long at most (consensus messages: the sender's own deadline).
    For(Duration),
    /// As long as the node asked still leads the group, as far as this
    /// node's own member of the group knows: a leader that is frozen or
    /// cut off keeps its connections, and a request sent to it would wait
    /// although another node has taken over.
    Leading(&'a str, Group, NodeId),
}

/// Clocks of two nodes further apart than this are out of step.
pub(super) const CLOCK_STEP_MS: i64 = 2_000;
/// How long a node is waited for to tell its time.
pub(super) const CLOCK_ASK: Duration = Duration::from_secs(2);
/// How often the other nodes are asked their time.
pub(super) const CLOCK_EVERY: Duration = Duration::from_secs(60);

/// How long the catalog's leader is asked how far it has got, and how long
/// this node's catalog is waited for to come as far.
pub(super) const CATALOG_ASK: Duration = Duration::from_secs(2);
/// How long a request looks for the leader of its group before it fails.
pub(super) const ROUTE_TIMEOUT: Duration = Duration::from_secs(10);
/// The longest any reply is waited for.
pub(super) const READ_TIMEOUT: Duration = Duration::from_secs(600);
/// How often a wait looks up whether it should go on.
pub(super) const WAIT_STEP: Duration = Duration::from_millis(200);

/// Reads a reply, asking `give_up` every `WAIT_STEP` while nothing arrives.
pub(super) fn read_reply(s: &mut Wire, mut give_up: impl FnMut() -> Option<Error>) -> Result<Msg> {
    fn fill(s: &mut Wire, buf: &mut [u8], give_up: &mut impl FnMut() -> Option<Error>) -> Result<()> {
        let mut at = 0;
        while at < buf.len() {
            match s.read(&mut buf[at..]) {
                Ok(0) => return Err(io_err("connection closed")),
                Ok(n) => at += n,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => {
                    if let Some(e) = give_up() {
                        return Err(e);
                    }
                }
                Err(e) => return Err(io_err(e)),
            }
        }
        Ok(())
    }
    s.set_read_timeout(Some(WAIT_STEP)).map_err(io_err)?;
    let mut len = [0u8; 4];
    fill(s, &mut len, &mut give_up)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err(io_err("frame too large"));
    }
    decode_frame(s, len, give_up)
}
