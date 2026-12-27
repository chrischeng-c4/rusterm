//! What the `context usage` thread costs (#453). Ignored: it measures, on
//! made-up conversation files. Start it with `--ignored --nocapture`.

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use super::*;
use crate::thread_cost;

#[test]
#[ignore = "a measurement"]
fn cost_of_the_thread() {
    let base = PathBuf::from(format!("/tmp/hg-context-cost-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let project = base.join("projects/the-project");
    fs::create_dir_all(&project).unwrap();
    for other in 0..100 {
        fs::create_dir_all(base.join(format!("projects/other-{other}"))).unwrap();
    }
    let line = "{\"type\":\"assistant\",\"message\":{\"model\":\"made-up\",\"content\":\"x\",\
                \"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n";
    let talks: Vec<PathBuf> = (0..8)
        .map(|at| {
            let path = project.join(format!("made-up-{at}.jsonl"));
            fs::write(&path, line.repeat(2000)).unwrap();
            path
        })
        .collect();
    // Two of the tabs have nothing said yet, so no file.
    let wants: Vec<Want> = (0..10)
        .map(|at| Want {
            tab_id: format!("00000000-0000-4000-8000-{at:012}"),
            session_id: format!("made-up-{at}"),
            projects: base.join("projects"),
            inspected: at == 0,
            shown: at < 4,
        })
        .collect();
    let worker = Worker::start(Some(base.clone()), PERIOD, |_| {});
    worker.want(wants);
    std::thread::sleep(Duration::from_secs(4));
    for at_work in [false, true] {
        let before = thread_cost::of_threads("context usage");
        let began = Instant::now();
        while began.elapsed() < Duration::from_secs(20) {
            if at_work {
                for path in &talks[..5] {
                    let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
                    file.write_all(line.as_bytes()).unwrap();
                }
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let after = thread_cost::of_threads("context usage");
        let secs = began.elapsed().as_secs_f64();
        println!(
            "context usage, five at work: {at_work}: user {:.1} ms, system {:.1} ms per minute",
            (after.0 - before.0).as_secs_f64() * 1000.0 * 60.0 / secs,
            (after.1 - before.1).as_secs_f64() * 1000.0 * 60.0 / secs,
        );
    }
    let _ = fs::remove_dir_all(&base);
}
