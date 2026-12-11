//! A directory server for sign-in tests: LDAPv3 simple bind and equality
//! search over plain TCP, enough for `LdapConfig::authenticate`.
//!
//! It answers what a real directory answers. A bind with a wrong password
//! or an unknown name gets `invalidCredentials` (49). A bind with a name and
//! an empty password is an unauthenticated bind and gets success, as many
//! servers give; the tests assert that no such bind ever arrives.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

pub const BASE_DN: &str = "dc=lab,dc=invalid";
pub const SERVICE_DN: &str = "uid=svc-bind,ou=services,dc=lab,dc=invalid";
pub const SERVICE_PASSWORD: &str = "service-bind-password";

#[derive(Clone)]
pub struct Person {
    pub uid: &'static str,
    pub password: &'static str,
    pub cn: &'static str,
    pub mail: &'static str,
}

impl Person {
    fn dn(&self) -> String {
        format!("uid={},ou=people,{}", self.uid, BASE_DN)
    }
}

#[derive(Default)]
pub struct Seen {
    pub connections: AtomicUsize,
    pub binds: AtomicUsize,
    pub empty_password_binds: AtomicUsize,
    pub searches: AtomicUsize,
    /// Every non-empty password a bind carried, in order.
    pub passwords: Mutex<Vec<String>>,
}

pub struct FakeDirectory {
    pub addr: SocketAddr,
    pub seen: Arc<Seen>,
    people: Arc<Mutex<Vec<Person>>>,
    /// Other names a search for the user name also finds: `(alias, uid)`.
    aliases: Aliases,
    accept: tokio::task::JoinHandle<()>,
}

type Aliases = Arc<Mutex<Vec<(String, &'static str)>>>;

impl FakeDirectory {
    pub async fn start(people: Vec<Person>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let seen = Arc::new(Seen::default());
        let people = Arc::new(Mutex::new(people));
        let aliases: Aliases = Arc::default();
        let (seen_for_task, people_for_task, aliases_for_task) =
            (seen.clone(), people.clone(), aliases.clone());
        let accept = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                seen_for_task.connections.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(serve(
                    stream,
                    seen_for_task.clone(),
                    people_for_task.clone(),
                    aliases_for_task.clone(),
                ));
            }
        });
        Self {
            addr,
            seen,
            people,
            aliases,
            accept,
        }
    }

    pub fn url(&self) -> String {
        format!("ldap://{}", self.addr)
    }

    /// Stop listening: later connections are refused, as when the
    /// directory host is down.
    pub async fn stop(&self) {
        self.accept.abort();
        // The listener closes when the aborted task is dropped.
        for _ in 0..200 {
            if TcpStream::connect(self.addr).await.is_err() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the fake directory still accepts connections");
    }

    /// Remove an entry, as when a person leaves.
    pub fn remove(&self, uid: &str) {
        self.people.lock().unwrap().retain(|p| p.uid != uid);
    }

    /// Let a search for `alias` find the entry of `uid`, as a filter like
    /// `(|(uid={0})(mail={0}))` does.
    pub fn add_alias(&self, alias: &str, uid: &'static str) {
        self.aliases
            .lock()
            .unwrap()
            .push((alias.to_lowercase(), uid));
    }

    pub fn connections(&self) -> usize {
        self.seen.connections.load(Ordering::SeqCst)
    }
}

impl Drop for FakeDirectory {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

// ---------------------------------------------------------------------------
// BER
// ---------------------------------------------------------------------------

/// One tag-length-value: `(tag, value, rest)`.
fn tlv(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = input.split_first()?;
    let (&first, rest) = rest.split_first()?;
    let (length, rest) = if first < 0x80 {
        (first as usize, rest)
    } else {
        let count = (first & 0x7f) as usize;
        if count == 0 || count > 4 || rest.len() < count {
            return None;
        }
        let length = rest[..count]
            .iter()
            .fold(0usize, |acc, byte| (acc << 8) | *byte as usize);
        (length, &rest[count..])
    };
    if rest.len() < length {
        return None;
    }
    Some((tag, &rest[..length], &rest[length..]))
}

fn encode(tag: u8, value: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    let length = value.len();
    if length < 0x80 {
        out.push(length as u8);
    } else if length <= 0xff {
        out.extend([0x81, length as u8]);
    } else {
        out.extend([0x82, (length >> 8) as u8, length as u8]);
    }
    out.extend(value);
    out
}

fn octets(text: &str) -> Vec<u8> {
    encode(0x04, text.as_bytes())
}

fn message(id: &[u8], operation: Vec<u8>) -> Vec<u8> {
    let mut body = encode(0x02, id);
    body.extend(operation);
    encode(0x30, &body)
}

/// BindResponse or SearchResultDone: a result code and two empty strings.
fn result(tag: u8, code: u8) -> Vec<u8> {
    let mut body = encode(0x0a, &[code]);
    body.extend(octets(""));
    body.extend(octets(""));
    encode(tag, &body)
}

fn entry(person: &Person) -> Vec<u8> {
    let attribute = |name: &str, value: &str| {
        let mut body = octets(name);
        body.extend(encode(0x31, &octets(value)));
        encode(0x30, &body)
    };
    let mut attributes = attribute("uid", person.uid);
    attributes.extend(attribute("cn", person.cn));
    attributes.extend(attribute("mail", person.mail));
    let mut body = octets(&person.dn());
    body.extend(encode(0x30, &attributes));
    encode(0x64, &body)
}

// ---------------------------------------------------------------------------
// One connection
// ---------------------------------------------------------------------------

const SUCCESS: u8 = 0;
const INVALID_CREDENTIALS: u8 = 49;
const INSUFFICIENT_ACCESS: u8 = 50;

/// The person a bind name means: the entry's DN, `uid@lab.invalid`, or
/// `LAB\uid`. Names are compared without regard to case, as directories do.
fn person_for_bind_name(people: &[Person], name: &str) -> Option<Person> {
    let name = name.to_lowercase();
    people
        .iter()
        .find(|p| {
            name == p.dn().to_lowercase()
                || name == format!("{}@lab.invalid", p.uid)
                || name == format!("lab\\{}", p.uid)
        })
        .cloned()
}

async fn serve(
    mut stream: TcpStream,
    seen: Arc<Seen>,
    people: Arc<Mutex<Vec<Person>>>,
    aliases: Aliases,
) {
    let mut buffer = Vec::new();
    let mut authenticated = false;
    loop {
        // Read until one whole message is buffered.
        let (id, operation_tag, operation, consumed) = loop {
            if let Some((0x30, body, rest)) = tlv(&buffer) {
                let consumed = buffer.len() - rest.len();
                let Some((0x02, id, after_id)) = tlv(body) else {
                    return;
                };
                let Some((tag, operation, _)) = tlv(after_id) else {
                    return;
                };
                break (id.to_vec(), tag, operation.to_vec(), consumed);
            }
            let mut chunk = [0u8; 1024];
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(read) => buffer.extend(&chunk[..read]),
            }
        };
        buffer.drain(..consumed);

        let mut reply = Vec::new();
        match operation_tag {
            // BindRequest: version, name, simple password.
            0x60 => {
                seen.binds.fetch_add(1, Ordering::SeqCst);
                let parsed = (|| {
                    let (_, _, rest) = tlv(&operation)?;
                    let (_, name, rest) = tlv(rest)?;
                    let (0x80, password, _) = tlv(rest)? else {
                        return None;
                    };
                    Some((
                        String::from_utf8_lossy(name).into_owned(),
                        String::from_utf8_lossy(password).into_owned(),
                    ))
                })();
                let Some((name, password)) = parsed else {
                    return;
                };
                let code = if password.is_empty() {
                    // An unauthenticated bind: accepted, proves nothing.
                    seen.empty_password_binds.fetch_add(1, Ordering::SeqCst);
                    authenticated = false;
                    SUCCESS
                } else {
                    seen.passwords.lock().unwrap().push(password.clone());
                    let known = people.lock().unwrap().clone();
                    let accepted = (name.eq_ignore_ascii_case(SERVICE_DN)
                        && password == SERVICE_PASSWORD)
                        || person_for_bind_name(&known, &name)
                            .is_some_and(|person| person.password == password);
                    authenticated = accepted;
                    if accepted {
                        SUCCESS
                    } else {
                        INVALID_CREDENTIALS
                    }
                };
                reply.extend(message(&id, result(0x61, code)));
            }
            // SearchRequest with an equality filter on the user name.
            0x63 => {
                seen.searches.fetch_add(1, Ordering::SeqCst);
                let wanted = (|| {
                    let mut rest = operation.as_slice();
                    // base, scope, deref, size limit, time limit, types only
                    for _ in 0..6 {
                        rest = tlv(rest)?.2;
                    }
                    let (0xa3, filter, _) = tlv(rest)? else {
                        return None;
                    };
                    let (_, _, value) = tlv(filter)?;
                    let (_, value, _) = tlv(value)?;
                    Some(String::from_utf8_lossy(value).to_lowercase())
                })();
                if !authenticated {
                    reply.extend(message(&id, result(0x65, INSUFFICIENT_ACCESS)));
                } else {
                    let known = people.lock().unwrap().clone();
                    let wanted = wanted.map(|name| {
                        aliases
                            .lock()
                            .unwrap()
                            .iter()
                            .find(|(alias, _)| *alias == name)
                            .map_or(name, |(_, uid)| uid.to_string())
                    });
                    if let Some(person) = known.iter().find(|p| Some(p.uid.to_string()) == wanted) {
                        reply.extend(message(&id, entry(person)));
                    }
                    reply.extend(message(&id, result(0x65, SUCCESS)));
                }
            }
            // UnbindRequest, or anything else: close.
            _ => return,
        }
        if stream.write_all(&reply).await.is_err() {
            return;
        }
    }
}
