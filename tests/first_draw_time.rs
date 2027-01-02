//! The time to shape the rows of a new screen for the first time (#410). It
//! needs no window: `cached_grid_rows` fills the row cache as a frame does
//! before it prepares the text. Every sample is a screen whose rows the cache
//! has not seen, with the fonts that Rusterm uses. The faces are loaded once
//! before the first sample, as they are after a window's first frame.
//!
//! It prints the lowest and the median of 40 samples, in the CPU time of the
//! thread that draws and in wall time. It checks nothing.
//! `cargo test --test first_draw_time -- --ignored --nocapture`

#[path = "support/home.rs"]
mod home;

use std::sync::Arc;
use std::time::{Duration, Instant};

use rusterm::{fonts, system_fallback_font_paths, FONT_FAMILY};
use surface::{Cell, CellFlags, CellGrid, Color, FontFamily};
use surface_wgpu::{cached_grid_rows, TextSystem};

const SAMPLES: usize = 40;
/// A pause before each sample, so that each one starts from an idle thread.
const PAUSE: Duration = Duration::from_millis(50);

/// The screens of the measurement: the size in cells and what the words are.
const CASES: [((usize, usize), Words, &str); 7] = [
    ((200, 60), Words::Half, "200x60 half Chinese"),
    ((200, 60), Words::All, "200x60 all Chinese"),
    ((200, 60), Words::Emoji, "200x60 emoji"),
    ((287, 158), Words::Half, "287x158 half Chinese"),
    ((287, 158), Words::All, "287x158 all Chinese"),
    ((287, 158), Words::Emoji, "287x158 emoji"),
    ((287, 158), Words::Latin, "287x158 Latin"),
];

#[derive(Clone, Copy)]
enum Words {
    /// Every second word is three Chinese characters, the others are hex.
    Half,
    /// Each word is three Chinese characters.
    All,
    /// Every second word starts with an emoji, the others are hex.
    Emoji,
    /// Every word is hex.
    Latin,
}

/// The CPU time of the calling thread, in ms.
fn cpu_ms() -> f64 {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is a valid timespec that the call fills in.
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) };
    time.tv_sec as f64 * 1e3 + time.tv_nsec as f64 / 1e6
}

/// Words of seven columns each, with a color of their own. `seed` changes the
/// text, so that no row of the cache is the same as before.
fn screen((columns, rows): (usize, usize), seed: usize, words: Words) -> Vec<Cell> {
    let mut x = seed as u32 * 7919 + 1;
    let mut next = move || {
        x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
        x
    };
    let mut cells = Vec::new();
    for _ in 0..rows {
        let mut row = Vec::new();
        for word in 0..columns / 7 {
            let n = next();
            let color = Color::rgb(
                (n >> 24) as u8 | 64,
                (n >> 16) as u8 | 64,
                (n >> 8) as u8 | 64,
            );
            let chinese = match words {
                Words::Half => word % 2 == 0,
                Words::All => true,
                Words::Emoji | Words::Latin => false,
            };
            let emoji = matches!(words, Words::Emoji) && word % 2 == 0;
            if emoji {
                let c = char::from_u32(0x1F600 + (n >> 12) % 80).unwrap();
                row.push(Cell::new(c, color, Color::TRANSPARENT).flags(CellFlags::WIDE));
                row.push(Cell::new(' ', color, Color::TRANSPARENT));
                row.extend(
                    format!("{:04x}", n >> 8)
                        .chars()
                        .map(|c| Cell::new(c, color, Color::TRANSPARENT)),
                );
            } else if chinese {
                for by in [8, 12, 16] {
                    let c = char::from_u32(0x4e00 + (n >> by) % 3000).unwrap();
                    row.push(Cell::new(c, color, Color::TRANSPARENT).flags(CellFlags::WIDE));
                    row.push(Cell::new(' ', color, Color::TRANSPARENT));
                }
            } else {
                let hex = format!("{:06x}", n >> 8);
                row.extend(hex.chars().map(|c| Cell::new(c, color, Color::TRANSPARENT)));
            }
            row.push(Cell::EMPTY);
        }
        row.resize(columns, Cell::EMPTY);
        cells.extend(row);
    }
    cells
}

fn grid((columns, rows): (usize, usize), cells: Vec<Cell>) -> CellGrid {
    CellGrid::new(columns as u32, rows as u32, cells)
        .unwrap()
        .font_family(FontFamily::Named(FONT_FAMILY.to_owned()))
        .ligatures(false)
}

/// The lowest and the median of `values`.
fn lowest_and_median(mut values: Vec<f64>) -> (f64, f64) {
    values.sort_by(f64::total_cmp);
    (values[0], values[values.len() / 2])
}

#[test]
#[ignore = "prints numbers, checks nothing"]
fn first_draw_of_a_new_screen() {
    let mut text = TextSystem::default();
    for font in fonts() {
        text.add_shared_font(Arc::new(font));
    }
    for path in system_fallback_font_paths() {
        let _ = text.add_font_file(path);
    }
    // The faces are loaded once, as they are after the first frame of a window.
    let (_, warm) = cached_grid_rows(
        &mut text,
        &[grid((200, 60), screen((200, 60), 0, Words::Half))],
    );
    drop(warm);
    println!("font {FONT_FAMILY}, {SAMPLES} samples per screen, pause {PAUSE:?}");
    for (size, words, label) in CASES {
        let (mut cpu, mut wall) = (Vec::new(), Vec::new());
        for sample in 0..SAMPLES {
            let shown = grid(size, screen(size, 1000 + sample, words));
            std::thread::sleep(PAUSE);
            let (cpu_start, wall_start) = (cpu_ms(), Instant::now());
            let (held, rows) = cached_grid_rows(&mut text, &[shown]);
            wall.push(wall_start.elapsed().as_secs_f64() * 1e3);
            cpu.push(cpu_ms() - cpu_start);
            assert!(held > 0, "{label}: no row was shaped");
            drop(rows);
        }
        let (cpu_low, cpu_median) = lowest_and_median(cpu);
        let (wall_low, wall_median) = lowest_and_median(wall);
        println!(
            "{label:<22} cpu lowest {cpu_low:>7.2} median {cpu_median:>7.2} ms | \
             wall lowest {wall_low:>7.2} median {wall_median:>7.2} ms"
        );
    }
}
