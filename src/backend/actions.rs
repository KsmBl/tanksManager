//! Actions taken against processes. Every one of these can fail for perfectly
//! normal reasons (permissions, a race with exit), so they return what went
//! wrong, one line each; an empty list is success.

use std::collections::{BTreeSet, HashMap};
use std::io;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};

use super::procs;
use super::util::home;

pub type Errors = Vec<String>;

pub struct Signal {
    pub label: &'static str,
    pub name: &'static str,
    pub number: i32,
    pub tip: &'static str,
}

const fn signal(label: &'static str, name: &'static str, number: i32, tip: &'static str) -> Signal {
    Signal {
        label,
        name,
        number,
        tip,
    }
}

pub const SIGNALS: &[Signal] = &[
    signal(
        "Terminate",
        "SIGTERM",
        libc::SIGTERM,
        "Ask the process to exit (SIGTERM)",
    ),
    signal(
        "Kill",
        "SIGKILL",
        libc::SIGKILL,
        "Force the process to exit (SIGKILL)",
    ),
    signal(
        "Interrupt",
        "SIGINT",
        libc::SIGINT,
        "As if you pressed Ctrl+C (SIGINT)",
    ),
    signal(
        "Hang up",
        "SIGHUP",
        libc::SIGHUP,
        "SIGHUP - many daemons reload their config",
    ),
    signal("Quit", "SIGQUIT", libc::SIGQUIT, "SIGQUIT"),
    signal(
        "Stop",
        "SIGSTOP",
        libc::SIGSTOP,
        "Suspend the process (SIGSTOP)",
    ),
    signal(
        "Continue",
        "SIGCONT",
        libc::SIGCONT,
        "Resume a suspended process (SIGCONT)",
    ),
];

pub const PRIORITIES: &[(&str, i32)] = &[
    ("Realtime", -20),
    ("High", -10),
    ("Above normal", -5),
    ("Normal", 0),
    ("Below normal", 5),
    ("Low", 19),
];

fn check(result: i32) -> io::Result<()> {
    if result == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Apply `act` to every pid, collecting failures instead of stopping.
fn each(pids: &[i32], act: impl Fn(i32) -> io::Result<()>) -> Errors {
    let mut errors = Vec::new();
    for &pid in pids {
        // To kill(2) zero and below mean process groups, or everything.
        if pid <= 0 {
            errors.push(format!("PID {pid}: not a process"));
            continue;
        }
        if let Err(e) = act(pid) {
            match e.raw_os_error() {
                Some(libc::ESRCH) => {} // already gone: what was wanted anyway
                Some(libc::EPERM | libc::EACCES) => {
                    errors.push(format!("PID {pid}: permission denied"))
                }
                _ => errors.push(format!("PID {pid}: {e}")),
            }
        }
    }
    errors
}

pub fn send_signal(pids: &[i32], number: i32) -> Errors {
    // SAFETY: kill only takes numbers, and `each` has ruled out pid <= 0.
    each(pids, |pid| check(unsafe { libc::kill(pid, number) }))
}

pub fn end_task(pids: &[i32]) -> Errors {
    send_signal(pids, libc::SIGTERM)
}

/// The pids and everything below them, children before their parents.
fn with_descendants(pids: &[i32], parents: &HashMap<i32, i32>) -> Vec<i32> {
    let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
    for (&pid, &ppid) in parents {
        children.entry(ppid).or_default().push(pid);
    }
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let mut queue: Vec<i32> = pids.to_vec();
    while let Some(pid) = queue.pop() {
        if seen.insert(pid) {
            out.push(pid);
            queue.extend(children.get(&pid).into_iter().flatten());
        }
    }
    out.reverse();
    out
}

pub fn end_tree(pids: &[i32]) -> Errors {
    let parents = procs::pids()
        .into_iter()
        .filter_map(|pid| Some((pid, procs::read_stat(pid)?.ppid)))
        .collect();
    end_task(&with_descendants(pids, &parents))
}

pub fn set_nice(pids: &[i32], nice: i32) -> Errors {
    each(pids, |pid| {
        // SAFETY: setpriority only takes numbers.
        check(unsafe { libc::setpriority(libc::PRIO_PROCESS, pid as libc::id_t, nice) })
    })
}

pub fn set_affinity(pids: &[i32], cpus: &[usize]) -> Errors {
    // SAFETY: a cpu_set_t is plain bits; indices past its end are skipped.
    let set = unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        for &cpu in cpus.iter().filter(|&&c| c < libc::CPU_SETSIZE as usize) {
            libc::CPU_SET(cpu, &mut set);
        }
        set
    };
    each(pids, |pid| {
        // SAFETY: the size given is that of the set pointed to.
        check(unsafe { libc::sched_setaffinity(pid, std::mem::size_of_val(&set), &set) })
    })
}

pub fn get_affinity(pid: i32) -> Option<Vec<usize>> {
    if pid <= 0 {
        return None;
    }
    // SAFETY: the kernel fills at most the size given, and only bits inside
    // the set are tested.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        check(libc::sched_getaffinity(
            pid,
            std::mem::size_of_val(&set),
            &mut set,
        ))
        .ok()?;
        Some(
            (0..libc::CPU_SETSIZE as usize)
                .filter(|&cpu| libc::CPU_ISSET(cpu, &set))
                .collect(),
        )
    }
}

/// Split a command the way a POSIX shell would, without running one.
fn split_command(text: &str) -> Result<Vec<String>, &'static str> {
    let mut out = Vec::new();
    let mut word: Option<String> = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\n' | '\r' => out.extend(word.take()),
            '\\' => word
                .get_or_insert_with(String::new)
                .push(chars.next().ok_or("nothing follows the last backslash")?),
            '\'' | '"' => {
                let word = word.get_or_insert_with(String::new);
                loop {
                    match chars.next().ok_or("a quote is not closed")? {
                        q if q == c => break,
                        '\\' if c == '"' => {
                            let next = chars.next().ok_or("a quote is not closed")?;
                            if !matches!(next, '"' | '\\' | '$' | '`') {
                                word.push('\\');
                            }
                            word.push(next);
                        }
                        other => word.push(other),
                    }
                }
            }
            other => word.get_or_insert_with(String::new).push(other),
        }
    }
    out.extend(word);
    Ok(out)
}

/// Start something and let it live on its own: in a session of its own, and
/// reaped when it ends so it does not linger as a zombie.
pub fn spawn_detached(program: &str, args: &[String]) -> io::Result<()> {
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(home())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe, which is all that is allowed
    // between fork and exec.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

pub fn run_new_task(command: &str, as_shell: bool) -> Errors {
    let command = command.trim();
    if command.is_empty() {
        return vec!["Nothing to run.".into()];
    }
    let argv = if as_shell {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
        Ok(vec![shell, "-c".into(), command.into()])
    } else {
        split_command(command)
    };
    let result = match argv {
        Ok(argv) if !argv.is_empty() => {
            spawn_detached(&argv[0], &argv[1..]).map_err(|e| e.to_string())
        }
        Ok(_) => Err("nothing to run".into()),
        Err(e) => Err(e.into()),
    };
    match result {
        Ok(()) => Vec::new(),
        Err(e) => vec![format!("Could not start '{command}': {e}")],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_are_split_like_a_shell_does() {
        let split = |t: &str| split_command(t).unwrap();
        assert_eq!(split("a  b\tc"), ["a", "b", "c"]);
        assert_eq!(
            split(r#"a "b c" 'd "e' f\ g """#),
            ["a", "b c", "d \"e", "f g", ""]
        );
        assert_eq!(split(r#""a\"b\n""#), ["a\"b\\n"]);
        assert!(split_command("a 'b").is_err());
        assert!(split_command("a \\").is_err());
    }

    #[test]
    fn a_tree_is_ended_from_the_leaves() {
        let parents = HashMap::from([(10, 1), (11, 10), (12, 11), (20, 1)]);
        assert_eq!(with_descendants(&[10], &parents), [12, 11, 10]);
        assert_eq!(with_descendants(&[10, 11], &parents).len(), 3);
        let cycle = HashMap::from([(5, 6), (6, 5)]);
        assert_eq!(with_descendants(&[5], &cycle).len(), 2);
    }

    #[test]
    fn process_groups_are_never_signalled() {
        for pid in [0, -1, -5] {
            assert_eq!(send_signal(&[pid], 0).len(), 1);
        }
    }

    #[test]
    fn a_child_can_be_managed_and_ended() {
        let mut child = Command::new("sleep").arg("60").spawn().unwrap();
        let pid = child.id() as i32;
        let cpus = get_affinity(pid).unwrap();
        assert!(!cpus.is_empty());
        assert!(set_affinity(&[pid], &cpus[..1]).is_empty());
        assert_eq!(get_affinity(pid).unwrap(), cpus[..1]);
        assert!(set_nice(&[pid], 7).is_empty());
        assert_eq!(procs::read_stat(pid).unwrap().nice, 7);
        assert!(end_task(&[pid]).is_empty());
        child.wait().unwrap();
        assert!(end_task(&[pid]).is_empty()); // gone already
    }
}
