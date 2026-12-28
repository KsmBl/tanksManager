//! The machine a window shows: this one, or another one reached over ssh.
//!
//! Everything the window asks of a machine goes through here: its samples,
//! its processes' actions and what it is.

use serde_json::json;

use super::actions::{self, Errors};
use super::remote::{Hello, Remote};
use super::sampler::{Deliver, Sampler};

pub enum Machine {
    Local(Hello),
    Remote(Remote),
}

impl Machine {
    pub fn local() -> Self {
        Machine::Local(Hello::of_this_machine())
    }

    pub fn is_remote(&self) -> bool {
        matches!(self, Machine::Remote(_))
    }

    pub fn name(&self) -> &str {
        match self {
            Machine::Local(hello) => &hello.name,
            Machine::Remote(remote) => remote.name(),
        }
    }

    /// Cores, CPU features and memory modules.
    pub fn about(&self) -> &Hello {
        match self {
            Machine::Local(hello) => hello,
            Machine::Remote(remote) => &remote.hello,
        }
    }

    pub fn close(&self) {
        if let Machine::Remote(remote) = self {
            remote.close();
        }
    }

    pub fn send_signal(&self, pids: &[i32], sig: i32) -> Errors {
        match self {
            Machine::Local(_) => actions::send_signal(pids, sig),
            Machine::Remote(r) => r.act("send_signal", json!({"pids": pids, "sig": sig})),
        }
    }

    pub fn end_task(&self, pids: &[i32]) -> Errors {
        match self {
            Machine::Local(_) => actions::end_task(pids),
            Machine::Remote(r) => r.act("end_task", json!({"pids": pids})),
        }
    }

    pub fn end_tree(&self, pids: &[i32]) -> Errors {
        match self {
            Machine::Local(_) => actions::end_tree(pids),
            Machine::Remote(r) => r.act("end_tree", json!({"pids": pids})),
        }
    }

    pub fn set_nice(&self, pids: &[i32], nice: i32) -> Errors {
        match self {
            Machine::Local(_) => actions::set_nice(pids, nice),
            Machine::Remote(r) => r.act("set_nice", json!({"pids": pids, "nice": nice})),
        }
    }

    pub fn set_affinity(&self, pids: &[i32], cpus: &[usize]) -> Errors {
        match self {
            Machine::Local(_) => actions::set_affinity(pids, cpus),
            Machine::Remote(r) => r.act("set_affinity", json!({"pids": pids, "cpus": cpus})),
        }
    }

    pub fn get_affinity(&self, pid: i32) -> Option<Vec<usize>> {
        match self {
            Machine::Local(_) => actions::get_affinity(pid),
            Machine::Remote(r) => r.get_affinity(pid),
        }
    }
}

/// The worker behind a window. A remote one samples over there, and this only
/// passes the wishes on.
pub enum Feed {
    Local(Sampler),
    Remote(std::sync::Arc<Machine>),
}

impl Feed {
    pub fn start(machine: &std::sync::Arc<Machine>, deliver: Deliver, interval: f64) -> Self {
        match &**machine {
            Machine::Local(_) => Feed::Local(Sampler::start(deliver, interval)),
            Machine::Remote(remote) => {
                remote.deliver_to(Some(deliver));
                let feed = Feed::Remote(machine.clone());
                feed.set_interval(interval);
                feed
            }
        }
    }

    fn ask(&self, message: serde_json::Value) {
        if let Feed::Remote(machine) = self {
            if let Machine::Remote(remote) = &**machine {
                let _ = remote.send(&message); // on_lost says so
            }
        }
    }

    pub fn set_interval(&self, seconds: f64) {
        match self {
            Feed::Local(s) => s.set_interval(seconds),
            Feed::Remote(_) => self.ask(json!({"t": "interval", "s": seconds})),
        }
    }

    pub fn set_paused(&self, paused: bool) {
        match self {
            Feed::Local(s) => s.set_paused(paused),
            Feed::Remote(_) => self.ask(json!({"t": "paused", "on": paused})),
        }
    }

    pub fn set_gpu_per_process(&self, on: bool) {
        match self {
            Feed::Local(s) => s.set_gpu_per_process(on),
            Feed::Remote(_) => self.ask(json!({"t": "gpu", "on": on})),
        }
    }

    pub fn refresh_now(&self) {
        match self {
            Feed::Local(s) => s.refresh_now(),
            Feed::Remote(_) => self.ask(json!({"t": "refresh"})),
        }
    }

    pub fn stop(&self) {
        match self {
            Feed::Local(s) => s.stop(),
            Feed::Remote(machine) => {
                if let Machine::Remote(remote) = &**machine {
                    remote.deliver_to(None);
                }
            }
        }
    }
}
