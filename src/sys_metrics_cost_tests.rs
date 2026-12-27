//! What the `rusterm-sys-metrics` thread costs (#453). Ignored: they measure,
//! on the processes of this Mac. Start one at a time, with
//! `--ignored --nocapture`.

use std::process::{Child, Command, Stdio};

use super::*;
use crate::home::Alone;
use crate::thread_cost;

const TABS: usize = 33;

struct Sleepers(Vec<Child>);

impl Drop for Sleepers {
    fn drop(&mut self) {
        for child in &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn sleepers() -> Sleepers {
    Sleepers(
        (0..TABS)
            .map(|_| {
                Command::new("/bin/sleep")
                    .arg("300")
                    .alone()
                    .stdin(Stdio::null())
                    .spawn()
                    .unwrap()
            })
            .collect(),
    )
}

#[test]
#[ignore = "a measurement"]
fn cost_of_the_thread() {
    let tabs = sleepers();
    let sampler = SysMetricsSampler::start(|_| {}).unwrap();
    sampler.set_roots(
        (1..)
            .zip(&tabs.0)
            .map(|(id, child)| (id, child.id()))
            .collect(),
    );
    sampler.set_process_roots(
        tabs.0
            .iter()
            .enumerate()
            .map(|(at, child)| processes::TabRoot {
                tab_id: at.to_string(),
                pid: child.id(),
            })
            .collect(),
    );
    let seen = crate::seen::Seen::default();
    sampler.watch(&seen);
    for (label, can_be_seen, time) in [("seen", true, 30), ("not seen", false, 60)] {
        seen.set(can_be_seen);
        thread::sleep(Duration::from_secs(5));
        let name = "rusterm-sys-metrics";
        let before = thread_cost::of_threads(name);
        let began = Instant::now();
        thread::sleep(Duration::from_secs(time));
        let after = thread_cost::of_threads(name);
        let secs = began.elapsed().as_secs_f64();
        println!(
            "rusterm-sys-metrics, {label}: user {:.1} ms, system {:.1} ms per minute",
            (after.0 - before.0).as_secs_f64() * 1000.0 * 60.0 / secs,
            (after.1 - before.1).as_secs_f64() * 1000.0 * 60.0 / secs,
        );
    }
}

#[test]
#[ignore = "a measurement"]
fn cost_of_the_parts_of_a_sample() {
    let tabs = sleepers();
    let roots: Vec<(SessionId, u32)> = (1..)
        .zip(&tabs.0)
        .map(|(id, child)| (id, child.id()))
        .collect();
    let iokit = CachedIoKit::open();
    let mut state = SamplerState::new();
    let request = ProcessRequest::default();
    let parts = [
        (
            "host values",
            thread_cost::one(30, || {
                read_cpu_ticks();
                read_memory();
                read_disk_space();
            }),
        ),
        (
            "GPU and disk transfer",
            thread_cost::one(30, || {
                iokit.sample_gpu();
                iokit.sample_disk_bytes();
            }),
        ),
        (
            "processes: the table",
            thread_cost::one(30, || {
                list_proc_samples();
            }),
        ),
        (
            "a whole sample",
            thread_cost::one(30, || {
                state.sample(&roots, &request);
            }),
        ),
    ];
    for (name, time) in parts {
        println!("{name}: {} µs", time.as_micros());
    }
}
