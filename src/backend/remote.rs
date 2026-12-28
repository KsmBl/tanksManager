//! Another machine's processes and performance, through a pipe such as ssh.
//!
//! `tanksmanager --serve` samples the machine it runs on and writes JSON
//! lines to stdout: first what the machine is, then a snapshot each interval.
//! It reads requests from stdin: the interval, pause, the GPU column, and the
//! process actions of the window, answered by id. `Remote` is the other end:
//! it starts `ssh HOST tanksmanager --serve` and stands in for this machine.

use std::collections::{BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::actions::{self, Errors};
use super::cpufeatures::read_flags;
use super::memmodules::read_memory_hardware;
use super::model::{MemoryHardware, Snapshot};
use super::procs::cpu_count;
use super::sampler::{Deliver, Sampler};
use super::system::{efficiency_cores, physical_cores};

const PROTOCOL: u64 = 1;
const HELLO: Duration = Duration::from_secs(30);
const ANSWER: Duration = Duration::from_secs(15);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a machine says about itself, once.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Hello {
    t: String,
    v: u64,
    #[serde(default)]
    pub name: String,
    pub nproc: usize,
    pub nproc_phys: usize,
    pub ecores: BTreeSet<usize>,
    #[serde(default)]
    pub flags: Vec<String>,
    #[serde(default)]
    pub memory: Option<MemoryHardware>,
}

pub fn hostname() -> String {
    super::util::read_or_empty("/proc/sys/kernel/hostname")
}

impl Hello {
    pub fn of_this_machine() -> Self {
        Hello {
            t: "hello".into(),
            v: PROTOCOL,
            name: hostname(),
            nproc: cpu_count(),
            nproc_phys: physical_cores(),
            ecores: efficiency_cores(),
            flags: read_flags("/proc/cpuinfo"),
            memory: read_memory_hardware(),
        }
    }
}

// -- the serving end ---------------------------------------------------------

/// What a window may ask of the machine; nothing else is done.
fn act(op: &str, args: &Value) -> Result<Value, String> {
    fn get<T: serde::de::DeserializeOwned>(args: &Value, key: &str) -> Result<T, String> {
        serde_json::from_value(args.get(key).cloned().unwrap_or(Value::Null))
            .map_err(|e| format!("{key}: {e}"))
    }
    let pids = || get::<Vec<i32>>(args, "pids");
    Ok(match op {
        "end_task" => json!(actions::end_task(&pids()?)),
        "end_tree" => json!(actions::end_tree(&pids()?)),
        "send_signal" => {
            let sig: i32 = get(args, "sig")?;
            if !actions::SIGNALS.iter().any(|s| s.number == sig) {
                return Err("not a signal".into());
            }
            json!(actions::send_signal(&pids()?, sig))
        }
        "set_nice" => json!(actions::set_nice(&pids()?, get(args, "nice")?)),
        "set_affinity" => json!(actions::set_affinity(
            &pids()?,
            &get::<Vec<usize>>(args, "cpus")?
        )),
        "get_affinity" => json!(actions::get_affinity(get(args, "pid")?)),
        _ => return Err("not an action".into()),
    })
}

/// Serve until stdin closes, which is how the window says goodbye.
pub fn serve() -> i32 {
    fn send(message: &impl Serialize) {
        // Whole lines: written piece by piece, a snapshot takes hundreds of
        // small writes.
        let mut out = std::io::stdout().lock();
        let sent = serde_json::to_vec(message)
            .map_err(std::io::Error::from)
            .and_then(|mut line| {
                line.push(b'\n');
                out.write_all(&line)
            })
            .and_then(|()| out.flush());
        if sent.is_err() {
            std::process::exit(0); // the window went away
        }
    }
    #[derive(Serialize)]
    struct Snap {
        t: &'static str,
        s: Snapshot,
    }

    send(&Hello::of_this_machine());
    let sampler = Sampler::start(Box::new(|s| send(&Snap { t: "snap", s })), 1.0);
    for line in std::io::stdin().lock().split(b'\n') {
        let Ok(line) = line else { break };
        let msg: Value = match serde_json::from_slice(&line) {
            Ok(msg) => msg,
            Err(e) => {
                send(&json!({"t": "res", "id": null, "error": e.to_string()}));
                continue;
            }
        };
        let on = msg["on"].as_bool().unwrap_or(false);
        match msg["t"].as_str() {
            Some("interval") => {
                if let Some(s) = msg["s"].as_f64() {
                    sampler.set_interval(s.clamp(0.05, 86400.0));
                }
            }
            Some("paused") => sampler.set_paused(on),
            Some("gpu") => sampler.set_gpu_per_process(on),
            Some("refresh") => sampler.refresh_now(),
            Some("act") => match act(msg["op"].as_str().unwrap_or(""), &msg["args"]) {
                Ok(r) => send(&json!({"t": "res", "id": msg["id"], "r": r})),
                Err(e) => send(&json!({"t": "res", "id": msg["id"], "error": e})),
            },
            _ => {}
        }
    }
    sampler.stop();
    0
}

// -- the window's end --------------------------------------------------------

#[derive(Deserialize)]
struct Message {
    t: String,
    #[serde(default)]
    s: Option<Snapshot>,
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    r: Value,
    #[serde(default)]
    error: Option<String>,
}

type Answer = Result<Value, String>;

/// Shared between the window and the thread that reads the pipe.
#[derive(Default)]
struct Inbox {
    deliver: Mutex<Option<Deliver>>,
    answers: Mutex<HashMap<u64, mpsc::Sender<Answer>>>,
    on_lost: Mutex<Option<Box<dyn Fn() + Send>>>,
}

pub struct Remote {
    host: String,
    pub hello: Hello,
    stdin: Mutex<Option<ChildStdin>>,
    child: Mutex<Child>,
    next: AtomicU64,
    inbox: Arc<Inbox>,
}

impl Remote {
    pub fn ssh(host: &str) -> Result<Self, String> {
        // ssh would read a host that starts with a dash as an option.
        if host.is_empty() || host.starts_with('-') {
            return Err(format!("'{host}' is not a host name"));
        }
        let argv = [
            "ssh",
            "-T",
            "-o",
            "BatchMode=yes",
            host,
            "tanksmanager",
            "--serve",
        ];
        Self::start(host, &argv.map(String::from))
    }

    /// Any command whose stdin and stdout reach a serving end will do.
    pub fn start(host: &str, argv: &[String]) -> Result<Self, String> {
        let mut child = Command::new(&argv[0])
            .args(&argv[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| format!("{host}: {e}"))?;
        let stdin = child.stdin.take();
        let mut out = BufReader::new(child.stdout.take().unwrap());
        let inbox = Arc::new(Inbox::default());
        let (tx, rx) = mpsc::channel();
        let reader = inbox.clone();
        std::thread::spawn(move || {
            let mut line = Vec::new();
            let _ = out.read_until(b'\n', &mut line);
            let hello = serde_json::from_slice::<Hello>(&line)
                .ok()
                .filter(|h| h.t == "hello" && h.v == PROTOCOL);
            let good = hello.is_some();
            let _ = tx.send(hello);
            if good {
                reader.read(out);
            }
        });
        let hello = rx.recv_timeout(HELLO).ok().flatten();
        let remote = Remote {
            host: host.into(),
            stdin: Mutex::new(stdin),
            child: Mutex::new(child),
            next: AtomicU64::new(1),
            hello: hello.clone().unwrap_or_default(),
            inbox,
        };
        if hello.is_none() {
            remote.close();
            return Err(format!(
                "{host} does not answer as tanksmanager --serve (is tanksManager installed there?)"
            ));
        }
        Ok(remote)
    }

    pub fn name(&self) -> &str {
        if self.hello.name.is_empty() {
            &self.host
        } else {
            &self.hello.name
        }
    }

    /// Called from another thread when the pipe closes.
    pub fn on_lost(&self, call: Box<dyn Fn() + Send>) {
        *lock(&self.inbox.on_lost) = Some(call);
    }

    pub fn deliver_to(&self, deliver: Option<Deliver>) {
        *lock(&self.inbox.deliver) = deliver;
    }

    pub fn send(&self, message: &Value) -> Result<(), String> {
        let line = format!("{message}\n");
        lock(&self.stdin)
            .as_mut()
            .and_then(|pipe| {
                pipe.write_all(line.as_bytes())
                    .and_then(|()| pipe.flush())
                    .ok()
            })
            .ok_or_else(|| format!("{}: the connection was lost", self.host))
    }

    /// Waits for the answer, so this must not run on the main loop.
    fn call(&self, op: &str, args: Value) -> Answer {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        lock(&self.inbox.answers).insert(id, tx);
        let answer = self
            .send(&json!({"t": "act", "id": id, "op": op, "args": args}))
            .and_then(|()| match rx.recv_timeout(ANSWER) {
                Ok(answer) => answer.map_err(|e| format!("{}: {e}", self.host)),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    Err(format!("{} did not answer", self.host))
                }
                Err(_) => Err(format!("{}: the connection was lost", self.host)),
            });
        lock(&self.inbox.answers).remove(&id);
        answer
    }

    /// An action whose answer is a list of errors, as the local ones have it.
    pub fn act(&self, op: &str, args: Value) -> Errors {
        self.call(op, args)
            .and_then(|r| serde_json::from_value(r).map_err(|e| format!("{}: {e}", self.host)))
            .unwrap_or_else(|e| vec![e])
    }

    pub fn get_affinity(&self, pid: i32) -> Option<Vec<usize>> {
        serde_json::from_value(self.call("get_affinity", json!({"pid": pid})).ok()?).ok()?
    }

    /// Closing its stdin ends the serving end; it is killed if it lingers.
    pub fn close(&self) {
        lock(&self.stdin).take();
        let mut child = lock(&self.child);
        let end = Instant::now() + Duration::from_secs(5);
        while Instant::now() < end {
            if !matches!(child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Inbox {
    fn read(&self, mut out: impl BufRead) {
        let mut line = Vec::new();
        while matches!(out.read_until(b'\n', &mut line), Ok(n) if n > 0) {
            // One bad line is no reason to stop: the next snapshot is
            // another chance.
            if let Ok(msg) = serde_json::from_slice::<Message>(&line) {
                match (msg.t.as_str(), msg.s, msg.id) {
                    ("snap", Some(snapshot), _) => {
                        if let Some(deliver) = &*lock(&self.deliver) {
                            deliver(snapshot);
                        }
                    }
                    ("res", _, Some(id)) => {
                        if let Some(waiting) = lock(&self.answers).remove(&id) {
                            let _ = waiting.send(msg.error.map_or(Ok(msg.r), Err));
                        }
                    }
                    _ => {}
                }
            }
            line.clear();
        }
        lock(&self.answers).clear(); // whoever still waits is told at once
        if let Some(lost) = &*lock(&self.on_lost) {
            lost();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::model::*;

    #[test]
    fn a_snapshot_comes_back_as_it_was() {
        let snap = Snapshot {
            system: SystemSnapshot {
                cpu_cores: vec![10.0, 56.0],
                load_avg: (1.0, 0.5, 0.25),
                temps: vec![("coretemp".into(), vec![("Package".into(), 51.0)])],
                gpus: vec![GpuInfo {
                    engines: vec![("3D".into(), 7.0)],
                    ..Default::default()
                }],
                drives: vec![DriveInfo {
                    mounts: vec![("/".into(), "btrfs".into(), 100, 50, 50.0)],
                    ..Default::default()
                }],
                ..Default::default()
            },
            procs: vec![ProcInfo {
                pid: 42,
                name: "worker".into(),
                ..Default::default()
            }],
        };
        let text = serde_json::to_string(&snap).unwrap();
        assert!(text.contains(r#""@":"SystemSnapshot""#));
        assert!(text.contains(r#""temps":{"@":"dict","items":[["coretemp",[["Package",51.0]]]]}"#));
        assert!(text.contains(r#""mem":{"@":"record","total":0"#));
        assert_eq!(serde_json::from_str::<Snapshot>(&text).unwrap(), snap);
    }

    #[test]
    fn only_listed_actions_are_done() {
        assert!(act("run_new_task", &json!({"command": "true"})).is_err());
        assert!(act("send_signal", &json!({"pids": [], "sig": 99})).is_err());
        assert!(act("end_task", &json!({})).is_err());
        assert_eq!(act("end_task", &json!({"pids": []})).unwrap(), json!([]));
    }

    #[test]
    fn a_machine_that_does_not_answer_is_said_so() {
        assert!(Remote::start("nowhere", &["true".into()]).is_err());
        assert!(Remote::start("nowhere", &["/definitely/not/here".into()]).is_err());
        assert!(Remote::ssh("-oProxyCommand=touch /tmp/x").is_err());
    }
}
