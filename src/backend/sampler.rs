//! The worker thread: samples on an interval and hands snapshots over, so the
//! interface never blocks on /proc.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use super::model::Snapshot;
use super::procs::ProcessSampler;
use super::system::SystemSampler;

/// Called from the worker thread.
pub type Deliver = Box<dyn Fn(Snapshot) + Send + Sync>;

struct State {
    interval: f64,
    paused: bool,
    gpu_per_process: bool,
    wake: bool,
    stop: bool,
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Wait out what is left of the interval - not the whole of it, or the
    /// time sampling took would make every speed run slower than it says.
    /// Returns false when it is time to stop.
    fn rest(&self, since: Instant) -> bool {
        let mut state = self.lock();
        loop {
            if state.stop {
                return false;
            }
            if state.wake {
                state.wake = false;
                return true;
            }
            let interval = if state.paused { 3600.0 } else { state.interval };
            let end = since + Duration::from_secs_f64(interval);
            let now = Instant::now();
            if now >= end {
                return true;
            }
            state = self
                .changed
                .wait_timeout(state, end - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

#[derive(Clone)]
pub struct Sampler(Arc<Shared>);

impl Sampler {
    pub fn start(deliver: Deliver, interval: f64) -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                interval,
                paused: false,
                gpu_per_process: false,
                wake: false,
                stop: false,
            }),
            changed: Condvar::new(),
        });
        let worker = shared.clone();
        std::thread::Builder::new()
            .name("sampler".into())
            .spawn(move || work(&worker, &deliver))
            .expect("the sampler thread could not be started");
        Sampler(shared)
    }

    fn change(&self, change: impl FnOnce(&mut State)) {
        change(&mut self.0.lock());
        self.0.changed.notify_all();
    }

    pub fn set_interval(&self, seconds: f64) {
        self.change(|s| (s.interval, s.wake) = (seconds, true));
    }

    pub fn set_paused(&self, paused: bool) {
        self.change(|s| (s.paused, s.wake) = (paused, s.wake || !paused));
    }

    /// Per-process GPU use costs a walk of every /proc/*/fdinfo, so it is
    /// only measured while the GPU column is on screen.
    pub fn set_gpu_per_process(&self, enabled: bool) {
        self.change(|s| s.gpu_per_process = enabled);
    }

    pub fn refresh_now(&self) {
        self.change(|s| s.wake = true);
    }

    pub fn stop(&self) {
        self.change(|s| s.stop = true);
    }
}

fn work(shared: &Shared, deliver: &Deliver) {
    let mut procs = ProcessSampler::new();
    let mut system = SystemSampler::new();
    let mut last = Instant::now();
    // A first pass for the deltas, so the first visible sample is real.
    procs.sample(0.0);
    std::thread::sleep(Duration::from_millis(250));
    loop {
        let now = Instant::now();
        let interval = now.duration_since(last).as_secs_f64().max(0.05);
        last = now;
        let per_process = {
            let state = shared.lock();
            if state.stop {
                return;
            }
            state.gpu_per_process
        };
        let mut list = procs.sample(interval);
        let threads = list.iter().map(|p| p.threads.max(0) as u64).sum();
        let sys = system.sample(interval, list.len() as u64, threads, per_process);
        if per_process {
            for p in &mut list {
                p.gpu = system.gpu_proc_busy().get(&p.pid).copied().unwrap_or(0.0);
            }
        }
        deliver(Snapshot {
            system: sys,
            procs: list,
        });
        if !shared.rest(now) {
            return;
        }
    }
}
