//! A proxy between a test application and its database server that loses replies on request: it
//! passes a chosen statement to the server, waits until the server has finished it, then closes
//! the connection without passing the reply on. The statement has run and committed, and the
//! application only sees its connection drop, as when a server fails over or a network breaks.
//!
//! It reads just enough of the PostgreSQL and MySQL protocols to see statements and their ends.
//! SQLite has no connection to lose: there the proxy does nothing and hands its URL back, so a
//! test's other assertions still run.

#![allow(dead_code, reason = "each test target uses some of it")]

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use super::support::{TestDriver, driver};

/// What to lose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lose {
    /// The statement's reply, once the server has run it.
    Reply,
    /// The reply to the `COMMIT` of the transaction the statement ran in.
    CommitReply,
    /// The connection drops at the `COMMIT` of the transaction the statement ran in, and the
    /// server only gets to that `COMMIT` half a second later.
    LateCommit,
    /// The statement itself: the connection drops before the server sees it.
    Request,
}

#[derive(Debug)]
struct Rule {
    /// Words the statement must contain, in order, once quotes are gone and it's lowercase.
    needle: String,
    lose: Lose,
    skip: usize,
    left: usize,
}

#[derive(Debug, Default)]
struct Shared {
    rules: Vec<Rule>,
    /// How many statements to pass on before losing one, whatever it is.
    nth: Option<(Lose, usize)>,
    lost: Vec<String>,
    seen: Vec<String>,
    /// The connections that are open, by number.
    open: HashMap<usize, [TcpStream; 2]>,
    opened: usize,
}

/// See the module's documentation.
#[derive(Debug, Clone)]
pub struct LossyProxy {
    shared: Arc<Mutex<Shared>>,
    /// The port it listens on, or `None` on SQLite.
    port: Option<u16>,
}

fn plain(sql: &str) -> String {
    sql.replace(['"', '`'], "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn lock(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

impl LossyProxy {
    /// Listen in front of the server `url` names.
    pub fn start(url: &str) -> Self {
        let shared = Arc::new(Mutex::new(Shared::default()));
        if driver() == TestDriver::Sqlite {
            return Self { shared, port: None };
        }
        let parsed = url::Url::parse(url).expect("a URL");
        let default = if driver() == TestDriver::Postgres {
            5432
        } else {
            3306
        };
        let upstream = (
            parsed.host_str().expect("a host").to_owned(),
            parsed.port().unwrap_or(default),
        );
        let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
        let port = listener.local_addr().unwrap().port();
        let state = Arc::clone(&shared);
        // Threads, not tasks: applications start it before the test's runtime exists. They end
        // with the process.
        std::thread::spawn(move || {
            for client in listener.incoming().flatten() {
                let Ok(server) = TcpStream::connect((upstream.0.as_str(), upstream.1)) else {
                    continue;
                };
                serve(&client, &server, &state);
            }
        });
        Self {
            shared,
            port: Some(port),
        }
    }

    /// `url` through this proxy, in plain text so it can read the statements.
    pub fn url(&self, url: &str) -> String {
        let Some(port) = self.port else {
            return url.to_owned();
        };
        let mut parsed = url::Url::parse(url).expect("a URL");
        parsed.set_host(Some("127.0.0.1")).unwrap();
        parsed.set_port(Some(port)).unwrap();
        let mode = if driver() == TestDriver::Postgres {
            ("sslmode", "disable")
        } else {
            ("ssl-mode", "disabled")
        };
        parsed.query_pairs_mut().append_pair(mode.0, mode.1);
        parsed.into()
    }

    /// Lose `what` for the next statement that contains `needle` (lowercase, without quotes).
    pub fn lose(&self, what: Lose, needle: &str) {
        self.lose_times(what, needle, 1);
    }

    /// [`lose`](Self::lose), `times` times over.
    pub fn lose_times(&self, what: Lose, needle: &str, times: usize) {
        self.rule(what, needle, 0, times);
    }

    /// [`lose`](Self::lose), after passing `skip` such statements on.
    pub fn lose_after(&self, what: Lose, needle: &str, skip: usize) {
        self.rule(what, needle, skip, 1);
    }

    fn rule(&self, what: Lose, needle: &str, skip: usize, left: usize) {
        lock(&self.shared).rules.push(Rule {
            needle: needle.to_owned(),
            lose: what,
            skip,
            left,
        });
    }

    /// Assert that exactly `expected` replies or requests have been lost, and none is still
    /// waiting to be. On SQLite nothing is ever lost.
    #[track_caller]
    pub fn assert_lost(&self, expected: usize) {
        if self.port.is_none() {
            return;
        }
        let shared = lock(&self.shared);
        assert_eq!(
            shared.lost.len(),
            expected,
            "lost {:?}; statements seen: {:#?}",
            shared.lost,
            shared.seen
        );
    }

    /// Lose `what` for the statement `n` statements from now, whatever it is. With
    /// [`take_lost`](Self::take_lost), a test can lose every statement of a run, one run each.
    pub fn lose_nth(&self, what: Lose, n: usize) {
        lock(&self.shared).nth = Some((what, n));
    }

    /// Drop every open connection, whatever it's doing.
    pub fn cut(&self) {
        for (_, [client, server]) in lock(&self.shared).open.drain() {
            close(&client, &server);
        }
    }

    /// How many statements with `needle` were sent since [`take_lost`](Self::take_lost).
    pub fn sent(&self, needle: &str) -> usize {
        let shared = lock(&self.shared);
        shared
            .seen
            .iter()
            .filter(|sql| sql.contains(needle))
            .count()
    }

    /// What [`lose_nth`](Self::lose_nth) lost, or `None` when the run had fewer statements, and
    /// start again.
    pub fn take_lost(&self) -> Option<String> {
        let mut shared = lock(&self.shared);
        shared.nth = None;
        shared.seen.clear();
        std::mem::take(&mut shared.lost).pop()
    }
}

/// Holds new connections once its proxy has lost something, until it's opened, as while a server
/// fails over. Connections that are open already keep working.
#[derive(Debug, Clone)]
pub struct Gate {
    armed: Arc<AtomicBool>,
    shut: Arc<AtomicBool>,
    proxy: LossyProxy,
    /// The port it listens on, or `None` on SQLite.
    port: Option<u16>,
}

impl Gate {
    /// Listen in front of `proxy`.
    pub fn start(proxy: &LossyProxy) -> Self {
        let mut gate = Self {
            armed: Arc::default(),
            shut: Arc::default(),
            proxy: proxy.clone(),
            port: None,
        };
        let Some(behind) = proxy.port else {
            return gate;
        };
        let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
        gate.port = Some(listener.local_addr().unwrap().port());
        let accepting = gate.clone();
        std::thread::spawn(move || {
            for client in listener.incoming().flatten() {
                let gate = accepting.clone();
                std::thread::spawn(move || {
                    while gate.is_shut() {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    let Ok(server) = TcpStream::connect(("127.0.0.1", behind)) else {
                        return;
                    };
                    let _ = client.set_nodelay(true);
                    let _ = server.set_nodelay(true);
                    for (mut from, mut to) in [
                        (client.try_clone().unwrap(), server.try_clone().unwrap()),
                        (server, client),
                    ] {
                        std::thread::spawn(move || {
                            let _ = std::io::copy(&mut from, &mut to);
                            close(&from, &to);
                        });
                    }
                });
            }
        });
        gate
    }

    /// `url`, one of its proxy's, through this gate.
    pub fn url(&self, url: &str) -> String {
        let Some(port) = self.port else {
            return url.to_owned();
        };
        let mut url = url::Url::parse(url).expect("a URL");
        url.set_port(Some(port)).unwrap();
        url.into()
    }

    /// Shut at the next loss.
    pub fn arm(&self) {
        self.proxy.take_lost();
        self.armed.store(true, Ordering::SeqCst);
    }

    fn is_shut(&self) -> bool {
        if self.armed.load(Ordering::SeqCst) && self.proxy.take_lost().is_some() {
            self.shut.store(true, Ordering::SeqCst);
            self.armed.store(false, Ordering::SeqCst);
        }
        self.shut.load(Ordering::SeqCst)
    }

    /// Wait until something is lost.
    pub async fn until_shut(&self) {
        for _ in 0..5000 {
            if self.is_shut() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        panic!("nothing was lost");
    }

    /// Let the waiting connections through.
    pub fn open(&self) {
        self.shut.store(false, Ordering::SeqCst);
    }
}

/// One connection's state, shared by its two directions.
#[derive(Default)]
struct Session {
    /// The statement whose reply is being lost.
    losing: Option<String>,
    /// The next `COMMIT`'s reply is to be lost.
    losing_commit: bool,
    /// The next `COMMIT` is to reach the server late, with its connection gone.
    late_commit: bool,
    /// MySQL: the statement being prepared, until the server numbers it.
    preparing: Option<String>,
    /// PostgreSQL: prepared statements by name. MySQL: by number.
    prepared: HashMap<Vec<u8>, String>,
}

enum Verdict {
    Pass,
    /// Close the client's connection now, and pass it on later.
    Late,
    Drop,
}

impl Session {
    /// The statement `sql` is about to run.
    fn runs(&mut self, sql: &str, shared: &Mutex<Shared>) -> Verdict {
        let sql = plain(sql);
        let mut shared = lock(shared);
        shared.seen.push(sql.clone());
        if sql == "commit" && self.losing_commit {
            self.losing_commit = false;
            self.losing = Some(sql);
            return Verdict::Pass;
        }
        if sql == "commit" && self.late_commit {
            self.late_commit = false;
            shared.lost.push(sql);
            return Verdict::Late;
        }
        match shared.nth {
            Some((lose, 0)) => {
                shared.nth = None;
                return self.lose(lose, sql, &mut shared);
            }
            Some((_, ref mut left)) => *left -= 1,
            None => {}
        }
        let Some(position) = shared
            .rules
            .iter()
            .position(|rule| rule.left > 0 && sql.contains(&rule.needle))
        else {
            return Verdict::Pass;
        };
        if shared.rules[position].skip > 0 {
            shared.rules[position].skip -= 1;
            return Verdict::Pass;
        }
        shared.rules[position].left -= 1;
        let lose = shared.rules[position].lose;
        self.lose(lose, sql, &mut shared)
    }

    fn lose(&mut self, what: Lose, sql: String, shared: &mut Shared) -> Verdict {
        match what {
            Lose::Reply => self.losing = Some(sql),
            Lose::CommitReply => self.losing_commit = true,
            Lose::LateCommit => self.late_commit = true,
            Lose::Request => {
                shared.lost.push(sql);
                return Verdict::Drop;
            }
        }
        Verdict::Pass
    }
}

fn close(client: &TcpStream, server: &TcpStream) {
    let _ = client.shutdown(Shutdown::Both);
    let _ = server.shutdown(Shutdown::Both);
}

fn serve(client: &TcpStream, server: &TcpStream, shared: &Arc<Mutex<Shared>>) {
    let _ = client.set_nodelay(true);
    let _ = server.set_nodelay(true);
    let session = Arc::new(Mutex::new(Session::default()));
    let number = {
        let mut shared = lock(shared);
        shared.opened += 1;
        let number = shared.opened;
        let streams = [client.try_clone().unwrap(), server.try_clone().unwrap()];
        shared.open.insert(number, streams);
        number
    };
    for up in [true, false] {
        let (mut from, mut to) = if up {
            (client.try_clone().unwrap(), server.try_clone().unwrap())
        } else {
            (server.try_clone().unwrap(), client.try_clone().unwrap())
        };
        let shared = Arc::clone(shared);
        let session = Arc::clone(&session);
        std::thread::spawn(move || {
            let postgres = driver() == TestDriver::Postgres;
            let mut first = up && postgres;
            while let Some(frame) = read_frame(&mut from, postgres, std::mem::take(&mut first)) {
                let mut session = session.lock().unwrap_or_else(PoisonError::into_inner);
                let pass = if up {
                    match from_client(&frame, postgres, &mut session, &shared) {
                        Verdict::Pass => true,
                        Verdict::Drop => false,
                        Verdict::Late => {
                            drop(session);
                            let _ = from.shutdown(Shutdown::Both);
                            std::thread::sleep(Duration::from_millis(500));
                            let _ = to.write_all(&frame.bytes);
                            // Time to run it, before its connection closes.
                            std::thread::sleep(Duration::from_millis(100));
                            break;
                        }
                    }
                } else {
                    from_server(&frame, postgres, &mut session, &shared)
                };
                drop(session);
                match pass {
                    true if to.write_all(&frame.bytes).is_ok() => {}
                    // A reply being lost, before its end: keep reading.
                    false if !up && !frame.ends(postgres) => {}
                    _ => break,
                }
            }
            close(&from, &to);
            lock(&shared).open.remove(&number);
        });
    }
}

struct Frame {
    bytes: Vec<u8>,
    /// PostgreSQL: the message's type. MySQL: the packet's sequence number.
    tag: u8,
    /// Where the payload starts in `bytes`.
    body: usize,
}

impl Frame {
    fn payload(&self) -> &[u8] {
        &self.bytes[self.body..]
    }

    /// Whether the server has finished a statement: PostgreSQL's `ReadyForQuery`, after any
    /// autocommit; in MySQL, the first packet of the reply comes after it.
    fn ends(&self, postgres: bool) -> bool {
        !postgres || self.tag == b'Z'
    }
}

fn read_frame(from: &mut TcpStream, postgres: bool, startup: bool) -> Option<Frame> {
    let mut read = |length: usize| {
        let mut bytes = vec![0; length];
        from.read_exact(&mut bytes).ok().map(|()| bytes)
    };
    let (mut bytes, length, tag) = if !postgres {
        let header = read(4)?;
        let length = u32::from_le_bytes([header[0], header[1], header[2], 0]);
        let tag = header[3];
        (header, length as usize, tag)
    } else if startup {
        let header = read(4)?;
        let length = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        (header, length as usize - 4, 0)
    } else {
        let header = read(5)?;
        let length = u32::from_be_bytes([header[1], header[2], header[3], header[4]]);
        let tag = header[0];
        (header, length as usize - 4, tag)
    };
    let body = bytes.len();
    bytes.extend(read(length)?);
    Some(Frame { bytes, tag, body })
}

fn until_nul(bytes: &[u8]) -> (&[u8], &[u8]) {
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    (&bytes[..end], bytes.get(end + 1..).unwrap_or_default())
}

fn from_client(
    frame: &Frame,
    postgres: bool,
    session: &mut Session,
    shared: &Mutex<Shared>,
) -> Verdict {
    let payload = frame.payload();
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let sql = if postgres {
        match frame.tag {
            b'Q' => text(until_nul(payload).0),
            b'P' => {
                let (name, rest) = until_nul(payload);
                session
                    .prepared
                    .insert(name.to_vec(), text(until_nul(rest).0));
                return Verdict::Pass;
            }
            b'B' => {
                let (_portal, rest) = until_nul(payload);
                match session.prepared.get(until_nul(rest).0) {
                    Some(sql) => sql.clone(),
                    None => return Verdict::Pass,
                }
            }
            _ => return Verdict::Pass,
        }
    } else {
        // A command starts a new sequence; other packets belong to the login.
        if frame.tag != 0 {
            return Verdict::Pass;
        }
        match payload.first() {
            Some(0x03) => text(&payload[1..]),
            Some(0x16) => {
                session.preparing = Some(text(&payload[1..]));
                return Verdict::Pass;
            }
            Some(0x17) => match payload.get(1..5).and_then(|id| session.prepared.get(id)) {
                Some(sql) => sql.clone(),
                None => return Verdict::Pass,
            },
            _ => return Verdict::Pass,
        }
    };
    session.runs(&sql, shared)
}

/// Whether to pass the server's `frame` on.
fn from_server(
    frame: &Frame,
    postgres: bool,
    session: &mut Session,
    shared: &Mutex<Shared>,
) -> bool {
    if session.losing.is_some() {
        if frame.ends(postgres)
            && let Some(sql) = session.losing.take()
        {
            lock(shared).lost.push(sql);
        }
        return false;
    }
    if let Some(sql) = session.preparing.take()
        && let Some(id) = frame.payload().get(1..5)
        && frame.payload().first() == Some(&0)
    {
        session.prepared.insert(id.to_vec(), sql);
    }
    true
}
