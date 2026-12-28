//! Adding up what several processes use between them.

use std::collections::{HashMap, HashSet};

use super::model::ProcInfo;

pub type Procs = HashMap<i32, ProcInfo>;

/// Which processes belong to each window-owning process.
///
/// An application is the process that owns the window plus everything it
/// started - a browser does nearly all of its work in children. A descendant
/// that owns a window of its own is a separate application, so what a
/// terminal or a launcher started is not billed to both: no pid is in two of
/// the sets.
pub fn app_pids(
    procs: &Procs,
    window_pids: impl IntoIterator<Item = i32>,
) -> HashMap<i32, HashSet<i32>> {
    let mut out: HashMap<i32, HashSet<i32>> = window_pids
        .into_iter()
        .filter(|pid| procs.contains_key(pid))
        .map(|pid| (pid, HashSet::from([pid])))
        .collect();
    let mut owner: HashMap<i32, Option<i32>> = out.keys().map(|&p| (p, Some(p))).collect();
    for &pid in procs.keys() {
        let mut chain = Vec::new();
        let mut cur = pid;
        while let Some(p) = procs.get(&cur) {
            if owner.contains_key(&cur) {
                break;
            }
            owner.insert(cur, None); // also what stops a ppid cycle
            chain.push(cur);
            cur = p.ppid;
        }
        if let Some(&Some(found)) = owner.get(&cur) {
            for &member in &chain {
                owner.insert(member, Some(found));
            }
            out.get_mut(&found).unwrap().extend(chain);
        }
    }
    out
}

/// (CPU percent, resident bytes) over the pids.
///
/// Memory is the sum of the Memory column, so pages that processes share are
/// counted in each of them.
pub fn total(procs: &Procs, pids: &HashSet<i32>, per_core: bool) -> (f64, u64) {
    pids.iter()
        .filter_map(|pid| procs.get(pid))
        .fold((0.0, 0), |(cpu, rss), p| {
            (cpu + if per_core { p.cpu_raw } else { p.cpu }, rss + p.rss)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn procs(rows: &[(i32, i32, f64, u64)]) -> Procs {
        rows.iter()
            .map(|&(pid, ppid, cpu, rss)| {
                (
                    pid,
                    ProcInfo {
                        pid,
                        ppid,
                        cpu,
                        cpu_raw: cpu * 4.0,
                        rss,
                        ..Default::default()
                    },
                )
            })
            .collect()
    }

    fn tree() -> Procs {
        procs(&[
            (1, 0, 0.0, 1),
            (10, 1, 1.0, 100),
            (11, 10, 2.0, 200),
            (12, 11, 3.0, 300),
            (20, 11, 4.0, 400),
            (21, 20, 5.0, 500),
            (30, 1, 6.0, 600),
        ])
    }

    #[test]
    fn descendants_belong_to_the_window() {
        let apps = app_pids(&tree(), [10]);
        assert_eq!(apps[&10], HashSet::from([10, 11, 12, 20, 21]));
    }

    #[test]
    fn a_nested_window_is_its_own_application() {
        let apps = app_pids(&tree(), [10, 20]);
        assert_eq!(apps[&10], HashSet::from([10, 11, 12]));
        assert_eq!(apps[&20], HashSet::from([20, 21]));
    }

    #[test]
    fn unknown_window_pids_are_left_out() {
        assert!(app_pids(&tree(), [0, 999]).is_empty());
    }

    #[test]
    fn a_parent_cycle_terminates() {
        let p = procs(&[(5, 6, 0.0, 0), (6, 5, 0.0, 0), (7, 1, 0.0, 0)]);
        assert_eq!(app_pids(&p, [7])[&7], HashSet::from([7]));
    }

    #[test]
    fn totals_skip_the_dead() {
        assert_eq!(
            total(&tree(), &HashSet::from([10, 11, 999]), false),
            (3.0, 300)
        );
        assert_eq!(total(&tree(), &HashSet::from([10, 11]), true), (12.0, 300));
    }
}
