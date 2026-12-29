//! Loopback-only demo: a single durable authority and independent worker processes.
//! Deliberately NOT an authenticated production transport or quorum service.
use atto_fencing::authority::{self, Guard, Record};
use atto_object_store::{Condition, Error, Object, ObjectStore, Version};
use atto_storage_sqlite::cas::SqliteCas;
use serde::{Deserialize, Serialize};
use std::{
    io::{self, BufRead, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    time::Duration,
};

const MAX_FRAME: usize = 1024 * 1024;
const MAX_VALUE: usize = 128 * 1024;
const ACTOR: &str = "counter";
#[derive(Serialize, Deserialize)]
enum Request {
    Get(String),
    Put {
        key: String,
        bytes: Vec<u8>,
        expected: Option<String>,
    },
}
#[derive(Serialize, Deserialize)]
enum Reply {
    Missing,
    Value { version: String, bytes: Vec<u8> },
    Stored(String),
    Conflict,
    Exhausted,
    Failed,
}
fn io_error(_: io::Error) -> Error {
    Error::Backend("loopback transport failed; write outcome may be unknown".into())
}
fn send<T: Serialize>(stream: &mut TcpStream, value: &T) -> io::Result<()> {
    let bytes = serde_json::to_vec(value).map_err(io::Error::other)?;
    if bytes.len() > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    stream.write_all(&(bytes.len() as u32).to_be_bytes())?;
    stream.write_all(&bytes)
}
fn recv<T: for<'a> Deserialize<'a>>(stream: &mut TcpStream) -> io::Result<T> {
    let mut len = [0; 4];
    stream.read_exact(&mut len)?;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let mut bytes = vec![0; len];
    stream.read_exact(&mut bytes)?;
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}
fn configure(stream: &TcpStream) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))
}
fn error_reply(e: Error) -> Reply {
    match e {
        Error::PreconditionFailed => Reply::Conflict,
        Error::Exhausted => Reply::Exhausted,
        _ => Reply::Failed,
    }
}
fn handle(store: &mut SqliteCas, request: Request) -> Reply {
    match request {
        Request::Get(key) => match store.get(&key) {
            Ok(None) => Reply::Missing,
            Ok(Some(o)) if o.bytes.len() <= MAX_VALUE => Reply::Value {
                version: o.version.0,
                bytes: o.bytes,
            },
            Ok(Some(_)) => Reply::Failed,
            Err(e) => error_reply(e),
        },
        Request::Put {
            key,
            bytes,
            expected,
        } => {
            if bytes.len() > MAX_VALUE {
                return Reply::Failed;
            }
            let condition = expected
                .map(|v| Condition::Match(Version(v)))
                .unwrap_or(Condition::Absent);
            match store.put(&key, bytes, condition) {
                Ok(v) => Reply::Stored(v.0),
                Err(e) => error_reply(e),
            }
        }
    }
}
fn server(db: &str, address: SocketAddr) -> Result<(), Box<dyn std::error::Error>> {
    if !address.ip().is_loopback() {
        return Err("demo server requires loopback".into());
    }
    let mut store = SqliteCas::open(db).map_err(|e| format!("{e:?}"))?;
    let listener = TcpListener::bind(address)?;
    println!("{}", listener.local_addr()?);
    io::stdout().flush()?;
    for incoming in listener.incoming() {
        let mut stream = incoming?;
        if configure(&stream).is_err() {
            continue;
        }
        if let Ok(request) = recv::<Request>(&mut stream) {
            let _ = send(&mut stream, &handle(&mut store, request));
        }
    }
    Ok(())
}
struct Client(SocketAddr);
impl Client {
    fn rpc(&self, request: &Request) -> Result<Reply, Error> {
        if !self.0.ip().is_loopback() {
            return Err(Error::Backend("loopback only".into()));
        }
        let mut s =
            TcpStream::connect_timeout(&self.0, Duration::from_secs(3)).map_err(io_error)?;
        configure(&s).map_err(io_error)?;
        send(&mut s, request).map_err(io_error)?;
        recv(&mut s).map_err(io_error)
    }
}
fn unexpected(r: Reply) -> Error {
    match r {
        Reply::Conflict => Error::PreconditionFailed,
        Reply::Exhausted => Error::Exhausted,
        _ => Error::Backend("authority request failed; reconcile before retry".into()),
    }
}
impl ObjectStore for Client {
    fn get(&self, key: &str) -> Result<Option<Object>, Error> {
        match self.rpc(&Request::Get(key.into()))? {
            Reply::Missing => Ok(None),
            Reply::Value { version, bytes } => Ok(Some(Object {
                version: Version(version),
                bytes,
            })),
            r => Err(unexpected(r)),
        }
    }
    fn put(&mut self, key: &str, bytes: Vec<u8>, condition: Condition) -> Result<Version, Error> {
        if bytes.len() > MAX_VALUE {
            return Err(Error::Backend("demo payload limit".into()));
        }
        let expected = match condition {
            Condition::Absent => None,
            Condition::Match(v) => Some(v.0),
        };
        match self.rpc(&Request::Put {
            key: key.into(),
            bytes,
            expected,
        })? {
            Reply::Stored(v) => Ok(Version(v)),
            r => Err(unexpected(r)),
        }
    }
}
fn print_record(r: &Record) {
    println!(
        "OK {} {} {} {:?} {}",
        r.owner,
        r.epoch,
        r.revision,
        r.phase,
        String::from_utf8_lossy(&r.payload)
    );
}
fn worker(address: SocketAddr, owner: &str) -> Result<(), Box<dyn std::error::Error>> {
    let mut client = Client(address);
    let mut guard: Option<Guard> = None;
    for line in io::stdin().lock().lines() {
        let line = line?;
        let words: Vec<_> = line.split_whitespace().collect();
        let result: Result<Record, String> = match words.as_slice() {
            ["quit"] => break,
            ["create", payload] => {
                authority::create(&mut client, ACTOR, owner, payload.as_bytes().to_vec())
                    .map_err(|e| format!("{e:?}"))
            }
            ["commit", payload] => match &guard {
                Some(g) => authority::commit(&mut client, ACTOR, g, payload.as_bytes().to_vec())
                    .map_err(|e| format!("{e:?}")),
                None => Err("no guard".into()),
            },
            ["take", source, epoch, revision] => {
                let source_guard = match (epoch.parse(), revision.parse()) {
                    (Ok(epoch), Ok(revision)) => Some(Guard {
                        owner: source.to_string(),
                        epoch,
                        revision,
                    }),
                    _ => None,
                };
                match source_guard {
                    Some(g) => atto_migration::prepare(&client, ACTOR, &g, owner, 0, |b| {
                        std::str::from_utf8(b).is_ok()
                    })
                    .and_then(|i| atto_migration::cutover(&mut client, &i))
                    .map_err(|e| format!("{e:?}")),
                    None => Err("bad guard".into()),
                }
            }
            ["sleep"] => match &guard {
                Some(g) => {
                    authority::hibernate(&mut client, ACTOR, g).map_err(|e| format!("{e:?}"))
                }
                None => Err("no guard".into()),
            },
            ["wake"] => authority::read(&client, ACTOR)
                .and_then(|r| authority::reactivate(&mut client, ACTOR, &r.guard(), owner))
                .map_err(|e| format!("{e:?}")),
            ["read"] => authority::read(&client, ACTOR).map_err(|e| format!("{e:?}")),
            _ => Err("unknown command".into()),
        };
        match result {
            Ok(r) => {
                if r.owner == owner && words.first() != Some(&"read") {
                    guard = Some(r.guard())
                }
                print_record(&r);
            }
            Err(e) => println!("ERR {e}"),
        }
        io::stdout().flush()?;
    }
    Ok(())
}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    match args.as_slice() {
        [_, mode, db, address] if mode == "server" => server(db, address.parse()?),
        [_, mode, address, owner] if mode == "worker" => worker(address.parse()?, owner),
        _ => Err(
            "usage: atto-open-infra-examples server DB 127.0.0.1:PORT | worker 127.0.0.1:PORT NODE"
                .into(),
        ),
    }
}
